//! src/asset_cache.rs —— 🦊 芙芙多開器 v4.0 共用遊戲靜態資源快取模組（零外部依賴、高併發原子寫入）
//! 讓 38 台共用一份 `cdn.example.com` 遊戲靜態資源（.fui / .atlas / .png / .js 等），
//! 嚴格排除動態簽章 / 登入 / 紅包請求，省下 ~9.7 GB SSD 並大幅加速進遊戲！

use serde_json::json;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 由 `FUFU_ASSET_HOSTS`（逗號分隔）設定允許快取的 CDN host。
/// 預設空 = 不快取，避免把特定遊戲／私人 CDN 寫死；需要共用快取時由使用者明確設定。
fn configured_hosts() -> Vec<String> {
    std::env::var("FUFU_ASSET_HOSTS")
        .ok()
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_ascii_lowercase())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default()
}
const STATIC_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "atlas", "fui", "bin", "js", "css", "mp3", "ogg", "wasm",
];
const MAX_FILE_SIZE: u64 = 16 * 1024 * 1024; // 單檔上限 16 MiB
const DEFAULT_MAX_BYTES: u64 = 1024 * 1024 * 1024 * 3 / 2; // 磁碟軟上限 1.5 GiB

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn fnv1a_64(data: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn hash_128_hex(s: &str) -> String {
    let bytes = s.as_bytes();
    let h1 = fnv1a_64(bytes);
    let rev: Vec<u8> = bytes.iter().rev().copied().collect();
    let h2 = fnv1a_64(&rev);
    format!("{:016x}{:016x}", h1, h2)
}

#[allow(dead_code)]
pub struct AssetCache {
    cache_dir: PathBuf,
    max_bytes: u64,
    hits: AtomicU64,
    misses: AtomicU64,
}

#[allow(dead_code)]
impl AssetCache {
    /// 建立共用快取實例，預設存於 `<base_dir>/shared_asset_cache`
    pub fn new(base_dir: &Path) -> Self {
        let cache_dir = base_dir.join("shared_asset_cache");
        let _ = fs::create_dir_all(&cache_dir);
        Self {
            cache_dir,
            max_bytes: DEFAULT_MAX_BYTES,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// 嚴格判斷 URL 是否允許快取（設定的白名單網域、純靜態副檔名、不含任何動態簽章參數）
    pub fn is_cacheable_url(url: &str) -> bool {
        let hosts = configured_hosts();
        Self::is_cacheable_url_for_hosts(url, &hosts)
    }

    /// 供測試／明確呼叫端使用：以指定 host 白名單判斷是否可快取。
    pub fn is_cacheable_url_for_hosts(url: &str, hosts: &[String]) -> bool {
        if hosts.is_empty() {
            return false;
        }
        let rest = if let Some(r) = url.strip_prefix("https://") {
            r
        } else {
            // 只允許 HTTPS，避免 CDN 明文傳輸被中間人替換。
            return false;
        };

        let (authority, path_and_query) = match rest.split_once('/') {
            Some((a, p)) => (a, p),
            None => return false,
        };
        let host = authority
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !hosts
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{}", d)))
        {
            return false;
        }

        // 嚴格排除任何帶動態憑證/簽章的查詢參數（絕不快取登入、uid 或紅包動態資料）
        if let Some((_, query_with_frag)) = path_and_query.split_once('?') {
            let q = query_with_frag
                .split('#')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            for bad in ["token=", "sign=", "uid=", "timestamp=", "session=", "auth="] {
                if q.contains(bad) {
                    return false;
                }
            }
        }

        // 先去掉 ?query 與 #fragment 再檢查靜態副檔名（確保 ?v=123 版本號資產能正常命中快取！）
        let path_only = path_and_query.split(['?', '#']).next().unwrap_or("");
        let filename = path_only.rsplit('/').next().unwrap_or("");
        let ext = match filename.rsplit_once('.') {
            Some((_, e)) => e,
            None => return false,
        };
        STATIC_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
    }

    /// 產生純 hex 雜湊鍵（零路徑穿越風險）
    pub fn key_for_url(url: &str) -> String {
        hash_128_hex(url)
    }

    fn data_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{}.dat", key))
    }

    fn meta_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{}.meta", key))
    }

    /// 讀取快取項目；命中回傳 `Some((content_type, body))`（無版本查詢參數的 .js/.bin 設 15 分鐘 TTL 防遊戲熱更白屏！）
    pub async fn get(&self, url: &str) -> Option<(String, Vec<u8>)> {
        if !Self::is_cacheable_url(url) {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let path_only = url.split(['?', '#']).next().unwrap_or("");
        let ext = path_only.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let short_ttl_secs: Option<u64> = if !url.contains('?') && (ext == "js" || ext == "bin") {
            Some(900)
        } else {
            None
        };
        let key = Self::key_for_url(url);
        let dp = self.data_path(&key);
        let mp = self.meta_path(&key);
        let res = tokio::task::spawn_blocking(move || -> Option<(String, Vec<u8>)> {
            if let Some(ttl) = short_ttl_secs {
                let mtime = fs::metadata(&dp).ok()?.modified().ok()?;
                if SystemTime::now().duration_since(mtime).ok()?.as_secs() > ttl {
                    return None;
                }
            }
            let ct = fs::read_to_string(&mp).ok()?;
            let body = fs::read(&dp).ok()?;
            Some((ct, body))
        })
        .await
        .ok()
        .flatten();

        if res.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        res
    }

    /// 一鍵清空共用快取目錄（遊戲大改版若遇異常資源可秒清）
    pub async fn clear_all(&self) -> usize {
        let cache_dir = self.cache_dir.clone();
        let removed = tokio::task::spawn_blocking(move || -> usize {
            let entries = match fs::read_dir(&cache_dir) {
                Ok(d) => d,
                Err(_) => return 0,
            };
            let mut cnt = 0usize;
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() && fs::remove_file(&p).is_ok() {
                    cnt += 1;
                }
            }
            cnt
        })
        .await
        .unwrap_or(0);
        self.hits.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
        removed
    }

    /// 寫入快取項目（每執行緒獨立唯一 `.tmp` 檔＋原子替換，Windows 高併發 0 搶鎖衝突！）
    pub async fn put(&self, url: &str, content_type: &str, body: &[u8]) -> io::Result<()> {
        if !Self::is_cacheable_url(url) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "url not cacheable",
            ));
        }
        if (body.len() as u64) > MAX_FILE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file size exceeds 16 MiB limit",
            ));
        }
        let key = Self::key_for_url(url);
        let dp = self.data_path(&key);
        let mp = self.meta_path(&key);
        let cache_dir = self.cache_dir.clone();
        let ct = content_type.to_string();
        let bytes = body.to_vec();

        tokio::task::spawn_blocking(move || -> io::Result<()> {
            let _ = fs::create_dir_all(&cache_dir);
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_d = cache_dir.join(format!("{}.{}.dat.tmp", key, seq));
            let tmp_m = cache_dir.join(format!("{}.{}.meta.tmp", key, seq));

            fs::write(&tmp_d, &bytes)?;
            if fs::rename(&tmp_d, &dp).is_err() {
                if dp.is_file() {
                    let _ = fs::remove_file(&tmp_d);
                } else {
                    fs::copy(&tmp_d, &dp)?;
                    let _ = fs::remove_file(&tmp_d);
                }
            }

            fs::write(&tmp_m, ct.as_bytes())?;
            if fs::rename(&tmp_m, &mp).is_err() {
                if mp.is_file() {
                    let _ = fs::remove_file(&tmp_m);
                } else {
                    fs::copy(&tmp_m, &mp)?;
                    let _ = fs::remove_file(&tmp_m);
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?
    }

    /// 取得快取命中率與磁碟空間統計
    pub fn stats(&self) -> serde_json::Value {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let hit_rate = if total == 0 {
            0.0
        } else {
            ((hits as f64 / total as f64) * 1000.0).round() / 1000.0
        };
        let mut files = 0usize;
        let mut total_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("dat") {
                    if let Ok(meta) = p.metadata() {
                        files += 1;
                        total_bytes += meta.len();
                    }
                }
            }
        }
        json!({
            "hits": hits,
            "misses": misses,
            "hit_rate": hit_rate,
            "files": files,
            "total_mb": ((total_bytes as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0
        })
    }

    /// 若總容量超過 `max_bytes`，依最舊修改時間 (LRU) 清理最舊資源與其 `.meta`
    pub async fn prune_if_needed(&self) -> usize {
        let cache_dir = self.cache_dir.clone();
        let max_bytes = self.max_bytes;
        tokio::task::spawn_blocking(move || -> usize {
            let entries = match fs::read_dir(&cache_dir) {
                Ok(d) => d,
                Err(_) => return 0,
            };
            let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("dat") {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                        files.push((path, modified, meta.len()));
                    }
                }
            }
            let mut total: u64 = files.iter().map(|(_, _, sz)| *sz).sum();
            if total <= max_bytes {
                return 0;
            }
            files.sort_by_key(|(_, mtime, _)| *mtime);
            let mut removed = 0usize;
            for (path, _, sz) in files {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(path.with_extension("meta"));
                total = total.saturating_sub(sz);
                removed += 1;
                if total <= max_bytes {
                    break;
                }
            }
            removed
        })
        .await
        .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn fresh_temp_dir(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "fufu_asset_cache_{}_{}_{}",
            tag,
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[tokio::test]
    async fn test_whitelist_and_static_ext() {
        let hosts = vec!["cdn.example.com".to_string()];
        assert!(!AssetCache::is_cacheable_url_for_hosts(
            "https://cdn.example.com/image.png?sign=abc123",
            &hosts
        ));
        assert!(!AssetCache::is_cacheable_url_for_hosts(
            "https://cdn.example.com/h5/demo/index.html?uid=123456789&timestamp=1700000000&sign=DEMO",
            &hosts
        ));
        assert!(!AssetCache::is_cacheable_url_for_hosts(
            "https://evil-cdn.example.com/assets/foo.fui",
            &hosts
        ));
        assert!(!AssetCache::is_cacheable_url_for_hosts(
            "http://cdn.example.com/assets/foo.fui",
            &hosts
        ));
        assert!(AssetCache::is_cacheable_url_for_hosts(
            "https://cdn.example.com/assets/foo.fui",
            &hosts
        ));
        assert!(AssetCache::is_cacheable_url_for_hosts(
            "https://cdn.example.com/assets/atlas0.png?v=20261128",
            &hosts
        ));
        assert!(!AssetCache::is_cacheable_url_for_hosts(
            "https://cdn.example.com/assets/foo.fui",
            &[]
        ));
    }

    fn enable_test_hosts() {
        // asset cache 的 host 白名單是 process env；測試共用同一個 host 清單。
        std::env::set_var("FUFU_ASSET_HOSTS", "cdn.example.com");
    }

    #[tokio::test]
    async fn test_put_get_and_stats() {
        enable_test_hosts();
        let base = fresh_temp_dir("consistency");
        let cache = AssetCache::new(&base);
        let url = "https://cdn.example.com/img/logo.png?v=1";
        cache.put(url, "image/png", b"dummydata").await.unwrap();
        let (ct, body) = cache.get(url).await.expect("should be cached");
        assert_eq!(ct, "image/png");
        assert_eq!(body, b"dummydata");
        let st = cache.stats();
        assert_eq!(st["files"].as_u64(), Some(1));
        assert_eq!(st["hits"].as_u64(), Some(1));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn test_concurrent_writes() {
        enable_test_hosts();
        let base = fresh_temp_dir("concurrent");
        let cache = Arc::new(AssetCache::new(&base));
        let url = "https://cdn.example.com/audio/theme.mp3";
        let data = vec![b'a'; 10 * 1024];
        let mut handles = Vec::new();
        for _ in 0..20 {
            let c = cache.clone();
            let d = data.clone();
            handles.push(tokio::spawn(async move {
                c.put(url, "audio/mpeg", &d).await
            }));
        }
        for h in handles {
            assert!(h.await.unwrap().is_ok());
        }
        let (got_ct, got_body) = cache.get(url).await.expect("should exist");
        assert_eq!(got_ct, "audio/mpeg");
        assert_eq!(got_body, data);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn test_prune_lru() {
        enable_test_hosts();
        let base = fresh_temp_dir("prune");
        let mut cache = AssetCache::new(&base);
        cache.max_bytes = 50 * 1024;
        let urls = [
            "https://cdn.example.com/a1.bin",
            "https://cdn.example.com/a2.bin",
            "https://cdn.example.com/a3.bin",
        ];
        cache
            .put(urls[0], "application/octet-stream", &vec![0u8; 30 * 1024])
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        cache
            .put(urls[1], "application/octet-stream", &vec![0u8; 30 * 1024])
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        cache
            .put(urls[2], "application/octet-stream", &vec![0u8; 10 * 1024])
            .await
            .unwrap();

        let removed = cache.prune_if_needed().await;
        assert_eq!(removed, 1);
        assert!(cache.get(urls[0]).await.is_none());
        assert!(cache.get(urls[1]).await.is_some());
        assert!(cache.get(urls[2]).await.is_some());
        let _ = fs::remove_dir_all(&base);
    }
}
