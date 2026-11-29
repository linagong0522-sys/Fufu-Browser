use crate::cdp::{CdpPool, ScreencastFrame};
use crate::manager::BrowserManager;
use crate::winapi;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex, RwLock};

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn gen_share_token(len: usize) -> String {
    // P1 修補：一律使用 Windows CNG CSPRNG；失敗則 fail closed，不再從 DPAPI 密文拼 token。
    winapi::random_alphanumeric(len).expect("系統 CSPRNG 不可用，拒絕產生分享 token")
}

fn gen_numeric_pin(digits: usize) -> String {
    // P1 修補：PIN 也使用 CSPRNG，移除 SHA1(DPAPI) 與可預測 fallback。
    winapi::random_digits(digits).expect("系統 CSPRNG 不可用，拒絕產生入場碼")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareLink {
    pub token: String,
    pub label: String,
    pub allowed_ids: Vec<u16>,
    #[serde(default = "default_true")]
    pub can_control: bool,
    /// 🤖 允許在小房間授權台號上執行自動化腳本教本與 .record 錄製檔（嚴格限縮於 allowed_ids！）
    #[serde(default)]
    pub can_scripts: bool,
    /// 🔗 允許在小房間授權台號之間開啟一控多同步（嚴格限縮於 allowed_ids！）
    #[serde(default = "default_true")]
    pub can_sync: bool,
    /// 門禁模式："timed"（⏱️ 限時入場碼，逾時連測試都不給測）| "fixed"（🔑 固定密碼）| "open"（🔓 免密）
    #[serde(default)]
    pub passcode_mode: String,
    /// 🔑 小房間密碼／限時入場碼（DPAPI 加密存放；空字串 = 無效）
    #[serde(default)]
    pub passcode: String,
    /// ⏱️ 限時入場碼有效截止時間 (Unix 秒)；0 = 已關門謝客（不開放新訪客測試密碼！）
    #[serde(default)]
    pub passcode_expires_at: u64,
    /// 隨機鹽：已入場訪客 Cookie 綁定此鹽；輪換即可瞬間踢除全部已入場訪客！
    #[serde(default)]
    pub auth_nonce: String,
    pub created_at: u64,
    /// 0 = 永久有效；否則為 Unix timestamp (秒)
    pub expires_at: u64,
    #[serde(default)]
    pub revoked: bool,
}

fn default_true() -> bool {
    true
}

impl ShareLink {
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at > 0 && now >= self.expires_at
    }

    pub fn effective_mode(&self) -> &str {
        match self.passcode_mode.as_str() {
            "timed" => "timed",
            "fixed" => "fixed",
            "open" => "open",
            _ => {
                if self.passcode.is_empty() {
                    "open"
                } else {
                    "fixed"
                }
            }
        }
    }

    /// 新訪客此刻是否被允許嘗試輸入密碼加入？（timed 逾時或關門時回傳 false，連測試密碼都不給測！）
    pub fn is_join_window_open(&self, now: u64) -> bool {
        match self.effective_mode() {
            "open" => true,
            "fixed" => !self.passcode.is_empty(),
            "timed" => !self.passcode.is_empty() && self.passcode_expires_at > now,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ShareLinkView {
    pub token: String,
    pub label: String,
    pub allowed_ids: Vec<u16>,
    pub can_control: bool,
    pub can_scripts: bool,
    pub can_sync: bool,
    pub passcode_mode: String,
    pub has_passcode: bool,
    pub join_window_open: bool,
    pub passcode_expires_at: u64,
    pub created_at: u64,
    pub expires_at: u64,
    pub revoked: bool,
    pub expired: bool,
    pub active: bool,
    pub online_now: bool,
    pub viewing_idx: Option<u16>,
}

pub struct ShareManager {
    path: PathBuf,
    links: RwLock<Vec<ShareLink>>,
    viewers: RwLock<HashMap<String, (u16, Instant)>>,
    /// 每個分享 token 的入場碼失敗次數（per-link，防分散式 IP 輪換爆破 6 碼 PIN）。
    pass_fails: AsyncMutex<HashMap<String, (u32, Instant)>>,
    /// 即時踢人／收回推播頻道（0ms 強制切斷對應 token 的所有線上 WebSocket！）
    kick_tx: broadcast::Sender<String>,
}

impl ShareManager {
    pub fn load(base_dir: PathBuf) -> Self {
        let path = base_dir.join("fufu_shares.json");
        let mut links: Vec<ShareLink> = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // P0 安全修補：舊連結若缺少或空 auth_nonce，載入時立即補產 16 碼高熵隨機鹽並持久化，杜絕公開 Token 偽造 Cookie！
        let mut patched = false;
        for l in &mut links {
            if l.auth_nonce.len() < 16 {
                l.auth_nonce = gen_share_token(16);
                patched = true;
            }
        }
        let (kick_tx, _) = broadcast::channel::<String>(64);
        let mgr = Self {
            path,
            links: RwLock::new(links),
            viewers: RwLock::new(HashMap::new()),
            pass_fails: AsyncMutex::new(HashMap::new()),
            kick_tx,
        };
        if patched {
            if let Ok(guard) = mgr.links.try_read() {
                let _ = mgr.persist_slice(&guard);
            }
        }
        mgr
    }

    pub fn subscribe_kicks(&self) -> broadcast::Receiver<String> {
        self.kick_tx.subscribe()
    }

    fn notify_kick(&self, token: &str) {
        let _ = self.kick_tx.send(token.to_string());
    }

    fn persist_slice(&self, list: &[ShareLink]) -> Result<(), String> {
        let txt = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
        winapi::atomic_write(&self.path, txt.as_bytes()).map_err(|e| e.to_string())
    }

    pub async fn list_views(&self) -> Vec<ShareLinkView> {
        let now = now_unix_secs();
        let links = self.links.read().await.clone();
        let viewers = self.viewers.read().await;
        links
            .into_iter()
            .map(|l| {
                let expired = l.is_expired(now);
                let active = !l.revoked && !expired;
                let (online_now, viewing_idx) = match viewers.get(&l.token) {
                    Some(&(idx, at)) if at.elapsed() < Duration::from_secs(20) => (true, Some(idx)),
                    _ => (false, None),
                };
                let mode = l.effective_mode().to_string();
                let join_open = l.is_join_window_open(now);
                let has_pass = mode != "open";
                ShareLinkView {
                    token: l.token,
                    label: l.label,
                    allowed_ids: l.allowed_ids,
                    can_control: l.can_control,
                    can_scripts: l.can_scripts,
                    can_sync: l.can_sync,
                    passcode_mode: mode,
                    has_passcode: has_pass,
                    join_window_open: join_open,
                    passcode_expires_at: l.passcode_expires_at,
                    created_at: l.created_at,
                    expires_at: l.expires_at,
                    revoked: l.revoked,
                    expired,
                    active,
                    online_now,
                    viewing_idx,
                }
            })
            .collect()
    }

    pub async fn create(
        &self,
        label: String,
        mut allowed_ids: Vec<u16>,
        can_control: bool,
        can_scripts: bool,
        can_sync: bool,
        passcode_mode: String,
        passcode: String,
        pin_minutes: u64,
        ttl_hours: u64,
    ) -> Result<(ShareLink, Option<String>), String> {
        allowed_ids.retain(|&id| id > 0 && id <= 500);
        allowed_ids.sort();
        allowed_ids.dedup();
        if allowed_ids.is_empty() {
            return Err("請至少勾選 1 台要加入小房間的機台！".to_string());
        }
        let now = now_unix_secs();
        let norm_mode = match passcode_mode.as_str() {
            "timed" => "timed",
            "fixed" => "fixed",
            "open" => "open",
            _ => {
                if passcode.trim().is_empty() {
                    "open"
                } else {
                    "fixed"
                }
            }
        };
        let (enc_pass, pass_exp, issued_pin) = match norm_mode {
            "timed" => {
                let pin = if passcode.trim().is_empty() {
                    gen_numeric_pin(6)
                } else {
                    passcode.trim().chars().take(24).collect()
                };
                let enc = winapi::dpapi_encrypt(&pin).unwrap_or_else(|_| pin.clone());
                let mins = pin_minutes.clamp(1, 1440);
                (enc, now.saturating_add(mins.saturating_mul(60)), Some(pin))
            }
            "fixed" => {
                let clean = passcode.trim();
                if clean.is_empty() {
                    return Err("固定密碼模式請輸入至少 1 字密碼（或改選 1 小時限時入場碼）".to_string());
                }
                let enc = winapi::dpapi_encrypt(clean).unwrap_or_else(|_| clean.to_string());
                (enc, 0, None)
            }
            _ => (String::new(), 0, None),
        };
        let clean_label = if label.trim().is_empty() {
            format!(
                "小房間 #{}",
                allowed_ids
                    .iter()
                    .map(|x| format!("{:03}", x))
                    .collect::<Vec<_>>()
                    .join(",#")
            )
        } else {
            label.trim().chars().take(40).collect()
        };
        let expires_at = if ttl_hours == 0 {
            0
        } else {
            now.saturating_add(ttl_hours.saturating_mul(3600))
        };
        let link = ShareLink {
            token: gen_share_token(24),
            label: clean_label,
            allowed_ids,
            can_control,
            can_scripts,
            can_sync,
            passcode_mode: norm_mode.to_string(),
            passcode: enc_pass,
            passcode_expires_at: pass_exp,
            auth_nonce: gen_share_token(16),
            created_at: now,
            expires_at,
            revoked: false,
        };
        let mut guard = self.links.write().await;
        guard.insert(0, link.clone());
        self.persist_slice(&guard)?;
        Ok((link, issued_pin))
    }

    /// 動態調整小房間成員與權限（原分享連結不變，熱生效！）
    pub async fn update(
        &self,
        token: &str,
        label: Option<String>,
        allowed_ids: Option<Vec<u16>>,
        can_control: Option<bool>,
        can_scripts: Option<bool>,
        can_sync: Option<bool>,
        passcode_mode: Option<String>,
        passcode: Option<String>,
    ) -> Result<ShareLink, String> {
        let mut guard = self.links.write().await;
        let item = guard
            .iter_mut()
            .find(|l| l.token == token)
            .ok_or_else(|| "找不到此分享房間".to_string())?;
        if let Some(mut ids) = allowed_ids {
            ids.retain(|&id| id > 0 && id <= 500);
            ids.sort();
            ids.dedup();
            if ids.is_empty() {
                return Err("小房間至少須保留 1 台機台！".to_string());
            }
            item.allowed_ids = ids;
        }
        if let Some(lbl) = label {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() {
                item.label = trimmed.chars().take(40).collect();
            }
        }
        if let Some(v) = can_control {
            item.can_control = v;
        }
        if let Some(v) = can_scripts {
            item.can_scripts = v;
        }
        if let Some(v) = can_sync {
            item.can_sync = v;
        }
        let mut mode_was_timed = false;
        if let Some(mode) = passcode_mode {
            match mode.as_str() {
                "open" => {
                    item.passcode_mode = "open".to_string();
                    item.passcode.clear();
                    item.passcode_expires_at = 0;
                }
                "timed" => {
                    mode_was_timed = true;
                    item.passcode_mode = "timed".to_string();
                    if item.passcode_expires_at == 0 {
                        item.passcode.clear();
                    }
                }
                "fixed" => {
                    item.passcode_mode = "fixed".to_string();
                    item.passcode_expires_at = 0;
                }
                _ => {}
            }
        }
        if let Some(raw_pass) = passcode {
            let clean = raw_pass.trim();
            if clean.is_empty() {
                // P1 修補：明確要求 timed 時忽略空 passcode，絕不靜默降級為免密 open！
                if !mode_was_timed && item.passcode_mode != "timed" {
                    item.passcode_mode = "open".to_string();
                    item.passcode.clear();
                    item.passcode_expires_at = 0;
                    item.auth_nonce = gen_share_token(16);
                }
            } else {
                item.passcode_mode = "fixed".to_string();
                item.passcode = winapi::dpapi_encrypt(clean).unwrap_or_else(|_| clean.to_string());
                item.passcode_expires_at = 0;
                item.auth_nonce = gen_share_token(16);
            }
        }
        let updated = item.clone();
        self.persist_slice(&guard)?;
        self.notify_kick(token);
        Ok(updated)
    }

    /// 🎲 產生一組全新「限時入場碼」（預設 60 分鐘有效）：
    /// 僅在該視窗內允許新訪客驗證進入，逾時後連密碼框都不開放測試！
    /// `kick_existing == false` 時保留已進房的舊訪客；`true` 則順便踢出所有舊訪客重驗！
    pub async fn issue_timed_pin(
        &self,
        token: &str,
        ttl_minutes: u64,
        kick_existing: bool,
    ) -> Result<(String, u64, ShareLink), String> {
        let mut guard = self.links.write().await;
        let item = guard
            .iter_mut()
            .find(|l| l.token == token)
            .ok_or_else(|| "找不到此分享房間".to_string())?;
        if item.revoked {
            return Err("此小房間已被收回，請建立新房間".to_string());
        }
        let pin = gen_numeric_pin(6);
        let now = now_unix_secs();
        let mins = ttl_minutes.clamp(1, 1440);
        let exp = now.saturating_add(mins.saturating_mul(60));
        item.passcode_mode = "timed".to_string();
        item.passcode = winapi::dpapi_encrypt(&pin).unwrap_or_else(|_| pin.clone());
        item.passcode_expires_at = exp;
        if kick_existing {
            item.auth_nonce = gen_share_token(16);
        }
        let updated = item.clone();
        self.persist_slice(&guard)?;
        if kick_existing {
            self.viewers.write().await.remove(token);
            self.notify_kick(token);
        }
        Ok((pin, exp, updated))
    }

    /// 🔒 立刻關閉敲門視窗（連測試密碼都不給測！）；若 `kick_existing == true` 同時輪換鹽值踢出所有已入場訪客！
    pub async fn close_join_window(
        &self,
        token: &str,
        kick_existing: bool,
    ) -> Result<ShareLink, String> {
        let mut guard = self.links.write().await;
        let item = guard
            .iter_mut()
            .find(|l| l.token == token)
            .ok_or_else(|| "找不到此分享房間".to_string())?;
        item.passcode_mode = "timed".to_string();
        item.passcode.clear();
        item.passcode_expires_at = 0;
        if kick_existing {
            item.auth_nonce = gen_share_token(16);
        }
        let updated = item.clone();
        self.persist_slice(&guard)?;
        if kick_existing {
            self.viewers.write().await.remove(token);
            self.notify_kick(token);
        }
        Ok(updated)
    }

    pub async fn revoke(&self, token: &str) -> Result<bool, String> {
        let mut guard = self.links.write().await;
        let mut changed = false;
        for l in guard.iter_mut() {
            if l.token == token {
                l.revoked = true;
                changed = true;
            }
        }
        if changed {
            self.persist_slice(&guard)?;
            self.viewers.write().await.remove(token);
            self.notify_kick(token);
        }
        Ok(changed)
    }

    pub async fn delete(&self, token: &str) -> Result<bool, String> {
        let mut guard = self.links.write().await;
        let before = guard.len();
        guard.retain(|l| l.token != token);
        let removed = guard.len() != before;
        if removed {
            self.persist_slice(&guard)?;
            self.viewers.write().await.remove(token);
            self.notify_kick(token);
        }
        Ok(removed)
    }

    /// 嚴格驗權（唯一入口）：檢查 token 存在、未吊銷、未過期、台號在白名單內、操控權限符合要求。
    pub async fn validate(
        &self,
        token: &str,
        want_idx: Option<u16>,
        need_control: bool,
    ) -> Result<ShareLink, &'static str> {
        if token.len() < 12 || token.len() > 64 || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err("無效的分享連結");
        }
        let now = now_unix_secs();
        let found = {
            let guard = self.links.read().await;
            guard.iter().find(|l| l.token == token).cloned()
        };
        let link = match found {
            Some(l) => l,
            None => return Err("分享連結不存在或已刪除"),
        };
        if link.revoked {
            return Err("此分享連結已被主人收回");
        }
        if link.is_expired(now) {
            return Err("此分享連結已過期");
        }
        if need_control && !link.can_control {
            return Err("此連結為「僅觀戰」權限，無法操作畫面");
        }
        if let Some(idx) = want_idx {
            if !link.allowed_ids.contains(&idx) {
                return Err("未授權存取此台機號");
            }
            self.viewers
                .write()
                .await
                .insert(token.to_string(), (idx, Instant::now()));
        }
        Ok(link)
    }

    /// 嚴格多台白名單驗權（供小房間一控多同步、腳本開跑/停止、錄製播放/停止使用）：
    /// 只要 ids 中夾帶任何 1 台不在本房間 allowed_ids 的台號，整筆請求立即拒絕！
    pub async fn validate_multi(
        &self,
        token: &str,
        ids: &[u16],
        need_control: bool,
        need_scripts: bool,
        need_sync: bool,
    ) -> Result<ShareLink, &'static str> {
        let link = self.validate(token, None, need_control).await?;
        if need_scripts && !link.can_scripts {
            return Err("此小房間未開放使用腳本與錄製功能");
        }
        if need_sync && !link.can_sync {
            return Err("此小房間未開放一控多同步功能");
        }
        if ids.is_empty() {
            return Err("請指定至少一台機號");
        }
        for &id in ids {
            if !link.allowed_ids.contains(&id) {
                return Err("包含未授權存取的機號，已拒絕執行");
            }
        }
        if let Some(&first) = ids.first() {
            self.viewers
                .write()
                .await
                .insert(token.to_string(), (first, Instant::now()));
        }
        Ok(link)
    }

    fn room_cookie_name(token: &str) -> String {
        let pre: String = token.chars().take(8).collect();
        format!("fufu_rm_{}", pre)
    }

    fn room_cookie_mac(link: &ShareLink) -> String {
        // 訪客已入場通行 Cookie 綁定 token + auth_nonce：
        // 1 小時敲門視窗關閉或發新 1 小時入場碼時，已進房的合法訪客不會被斷線；
        // 房主一按「踢除舊訪客 / 改固定密碼 / 一鍵收回」輪換 auth_nonce，立刻全體作廢！
        let mut h = Sha1::new();
        h.update(link.token.as_bytes());
        h.update(b":");
        h.update(link.auth_nonce.as_bytes());
        let dig = h.finalize();
        let mut hex = String::with_capacity(40);
        for b in dig {
            hex.push_str(&format!("{:02x}", b));
        }
        hex
    }

    /// 檢查該請求是否已通過此小房間的入場驗證（免密房間直接回傳 true；無有效 auth_nonce 一律 Fail-Closed 拒絕！）
    pub fn is_cookie_authorized(link: &ShareLink, cookie_header: Option<&str>) -> bool {
        if link.effective_mode() == "open" {
            return true;
        }
        if link.auth_nonce.len() < 16 {
            return false;
        }
        let hdr = match cookie_header {
            Some(s) => s,
            None => return false,
        };
        let want_prefix = format!("{}=", Self::room_cookie_name(&link.token));
        let want_val = Self::room_cookie_mac(link);
        hdr.split(';').any(|kv| {
            kv.trim()
                .strip_prefix(&want_prefix)
                .map(|v| v == want_val)
                .unwrap_or(false)
        })
    }

    /// 驗證訪客輸入的小房間密碼／1小時限時入場碼：
    /// 若為限時模式且已逾時／關門，**直接拒絕連密碼都不比對（防任何試碼！）**
    /// P1 修補：per-link 失敗鎖定（10 次 / 15 分鐘），避免攻擊者用大量 IP 分散爆破 6 碼 PIN。
    pub async fn unlock_with_passcode(
        &self,
        token: &str,
        input_pass: &str,
        secure_cookie: bool,
    ) -> Result<String, &'static str> {
        let link = self.validate(token, None, false).await?;
        if link.effective_mode() == "open" {
            return Ok(String::new());
        }
        let now = now_unix_secs();
        if !link.is_join_window_open(now) {
            return Err("門已關閉：目前未開放新訪客加入（不開放測試密碼），請向房主索取新的 1 小時入場碼");
        }
        {
            let mut fails = self.pass_fails.lock().await;
            if let Some((cnt, since)) = fails.get(token) {
                if *cnt >= 10 && since.elapsed() < Duration::from_secs(900) {
                    return Err("入場碼錯誤次數過多，請 15 分鐘後再試");
                }
                if since.elapsed() >= Duration::from_secs(900) {
                    fails.remove(token);
                }
            }
        }
        let expected = winapi::dpapi_decrypt(&link.passcode);
        if expected.is_empty() || input_pass.trim() != expected {
            let mut fails = self.pass_fails.lock().await;
            if fails.len() >= 4096 {
                fails.clear();
            }
            let entry = fails.entry(token.to_string()).or_insert((0, Instant::now()));
            if entry.1.elapsed() >= Duration::from_secs(900) {
                *entry = (1, Instant::now());
            } else {
                entry.0 += 1;
            }
            return Err("入場密碼錯誤，請再試一次");
        }
        self.pass_fails.lock().await.remove(token);
        let cname = Self::room_cookie_name(&link.token);
        let mac = Self::room_cookie_mac(&link);
        let secure = if secure_cookie { "; Secure" } else { "" };
        Ok(format!(
            "{}={}; Path=/; Max-Age=604800; HttpOnly; SameSite=Strict{}",
            cname, mac, secure
        ))
    }
}

// ====== 多人共享截圖快取（避免同台多訪客同時拉流重複轟炸 Chrome CDP！）======

struct CachedFrame {
    bytes: Vec<u8>,
    game_ratio: f64,
    quality: u8,
    at: Instant,
}

pub struct FrameHub {
    slots: AsyncMutex<HashMap<u16, Arc<AsyncMutex<Option<CachedFrame>>>>>,
}

impl FrameHub {
    pub fn new() -> Self {
        Self {
            slots: AsyncMutex::new(HashMap::new()),
        }
    }

    /// 取得該台最新畫面 JPEG ＋ 純遊戲區寬度占比：75ms 內且畫質需求相近直接複用快取，確保多人看同台 0 額外 CDP 負載！
    pub async fn get_frame(&self, cdp: &CdpPool, idx: u16, quality: u8) -> Result<(Vec<u8>, f64), String> {
        let slot = {
            let mut m = self.slots.lock().await;
            m.entry(idx)
                .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
                .clone()
        };
        let mut g = slot.lock().await;
        if let Some(ref cached) = *g {
            if cached.at.elapsed() < Duration::from_millis(75)
                && cached.quality.abs_diff(quality) <= 15
            {
                return Ok((cached.bytes.clone(), cached.game_ratio));
            }
        }
        let (bytes, game_ratio) = cdp.screenshot_jpeg_meta(19200 + idx, quality).await?;
        *g = Some(CachedFrame {
            bytes: bytes.clone(),
            game_ratio,
            quality,
            at: Instant::now(),
        });
        Ok((bytes, game_ratio))
    }
}

// ====== 🦊 芙芙Link v4.1：WebSocket 主動推流中樞（CDP Page.startScreencast ＋ 智慧動態提幀）======

/// 封裝二進位推流幀：[8 bytes little-endian f64 game_ratio] + [raw JPEG bytes]
pub fn encode_ws_binary_frame(game_ratio: f64, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + jpeg.len());
    out.extend_from_slice(&game_ratio.to_le_bytes());
    out.extend_from_slice(jpeg);
    out
}

struct ScreencastChannel {
    tx: watch::Sender<Option<Arc<ScreencastFrame>>>,
    stop: Arc<AtomicBool>,
    viewers: Arc<std::sync::atomic::AtomicUsize>,
    online: Arc<AtomicBool>,
    quality: u8,
    every_nth: u8,
    boost_fps: u16,
    hd_tier: u8,
}

pub struct ScreencastHub {
    channels: Arc<AsyncMutex<HashMap<u16, ScreencastChannel>>>,
}

pub struct ScreencastSubscription {
    pub idx: u16,
    pub rx: watch::Receiver<Option<Arc<ScreencastFrame>>>,
    pub online: Arc<AtomicBool>,
    hub: Arc<ScreencastHub>,
    cdp: Arc<CdpPool>,
    mgr: Arc<RwLock<BrowserManager>>,
    other_active_fn: Arc<dyn Fn(u16) -> bool + Send + Sync>,
    viewers: Arc<std::sync::atomic::AtomicUsize>,
    released: bool,
}

impl Drop for ScreencastSubscription {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let prev = self.viewers.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            // 最後一位訪客離開：給 3 秒切台緩衝期；驗 Arc::ptr_eq 且確認 H.264 端也無人看才降幀與還原視窗！
            let hub = self.hub.clone();
            let cdp = self.cdp.clone();
            let mgr = self.mgr.clone();
            let other_active = self.other_active_fn.clone();
            let idx = self.idx;
            let viewers = self.viewers.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if viewers.load(Ordering::SeqCst) > 0 {
                    return;
                }
                let stopped = {
                    let mut map = hub.channels.lock().await;
                    if let Some(ch) = map.get(&idx) {
                        if Arc::ptr_eq(&ch.viewers, &viewers) && ch.viewers.load(Ordering::SeqCst) == 0 {
                            ch.stop.store(true, Ordering::SeqCst);
                            map.remove(&idx);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if stopped && !other_active(idx) {
                    let normal_fps = {
                        let g = mgr.read().await;
                        g.configs.get(&idx).map(|c| c.fps).unwrap_or(10)
                    };
                    let port = 19200 + idx;
                    if BrowserManager::is_cdp_alive_async(port).await {
                        let _ = cdp.set_fps(port, normal_fps).await;
                        cdp.restore_hd_window(idx).await;
                    }
                }
            });
        }
    }
}

impl ScreencastHub {
    pub fn new() -> Self {
        Self {
            channels: Arc::new(AsyncMutex::new(HashMap::new())),
        }
    }

    /// 涵蓋 3 秒緩衝期（只要頻道仍在 map 中）避免背景 auto_bg_fps 提早互搶鎖幀
    pub async fn is_boosted(&self, idx: u16) -> bool {
        let map = self.channels.lock().await;
        map.contains_key(&idx)
    }

    pub fn is_boosted_sync(&self, idx: u16) -> bool {
        self.channels
            .try_lock()
            .map(|m| m.get(&idx).map(|c| c.viewers.load(Ordering::SeqCst) > 0).unwrap_or(false))
            .unwrap_or(true)
    }

    pub async fn stop_all(&self) {
        let mut map = self.channels.lock().await;
        for (_, ch) in map.drain() {
            ch.stop.store(true, Ordering::SeqCst);
        }
    }

    /// `hd_tier`: 0 = 原視窗（省流）, 1 = 真高清 560x920（預設）, 2 = 超清 640x1040
    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe(
        self: &Arc<Self>,
        idx: u16,
        quality: u8,
        every_nth: u8,
        boost_fps: u16,
        hd_tier: u8,
        cdp: Arc<CdpPool>,
        mgr: Arc<RwLock<BrowserManager>>,
        other_active_fn: Arc<dyn Fn(u16) -> bool + Send + Sync>,
    ) -> ScreencastSubscription {
        let q = quality.clamp(35, 96);
        let nth = every_nth.clamp(1, 3);
        let want_fps = boost_fps.clamp(10, 60);
        let want_hd = hd_tier.min(2);

        let (rx, viewers, online, stop_flag, need_boost_fps, need_hd_apply) = {
            let mut map = self.channels.lock().await;
            let reuse = map.get(&idx).map(|ch| {
                let vc = ch.viewers.load(Ordering::SeqCst);
                let param_close = ch.quality.abs_diff(q) <= 10 && ch.every_nth == nth;
                !ch.stop.load(Ordering::SeqCst) && (param_close || vc > 0)
            });

            if reuse == Some(true) {
                let ch = map.get_mut(&idx).unwrap();
                ch.viewers.fetch_add(1, Ordering::SeqCst);
                let boost_changed = want_fps > ch.boost_fps;
                if boost_changed {
                    ch.boost_fps = want_fps;
                }
                let hd_changed = want_hd != ch.hd_tier && ch.viewers.load(Ordering::SeqCst) == 1;
                if hd_changed {
                    ch.hd_tier = want_hd;
                }
                (
                    ch.tx.subscribe(),
                    ch.viewers.clone(),
                    ch.online.clone(),
                    ch.stop.clone(),
                    if boost_changed { Some(ch.boost_fps) } else { None },
                    if hd_changed { Some(want_hd) } else { None },
                )
            } else {
                if let Some(old) = map.remove(&idx) {
                    old.stop.store(true, Ordering::SeqCst);
                }
                let (tx, rx) = watch::channel(None);
                let stop = Arc::new(AtomicBool::new(false));
                let viewers = Arc::new(std::sync::atomic::AtomicUsize::new(1));
                let online = Arc::new(AtomicBool::new(true));

                let tx_bg = tx.clone();
                let stop_bg = stop.clone();
                let online_bg = online.clone();
                let port = 19200 + idx;
                tokio::spawn(async move {
                    while !stop_bg.load(Ordering::Relaxed) {
                        // 無訂閱者在 3 秒緩衝期時暫停重連 Chrome，避免空轉開關 screencast！
                        if tx_bg.receiver_count() == 0 {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            continue;
                        }
                        if BrowserManager::is_cdp_alive_async(port).await {
                            online_bg.store(true, Ordering::Relaxed);
                            let res = CdpPool::run_screencast_session(
                                port,
                                q,
                                nth,
                                tx_bg.clone(),
                                stop_bg.clone(),
                            )
                            .await;
                            if res.is_err() {
                                online_bg.store(false, Ordering::Relaxed);
                            }
                        } else {
                            online_bg.store(false, Ordering::Relaxed);
                        }
                        if stop_bg.load(Ordering::Relaxed) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                    }
                });

                map.insert(
                    idx,
                    ScreencastChannel {
                        tx,
                        stop: stop.clone(),
                        viewers: viewers.clone(),
                        online: online.clone(),
                        quality: q,
                        every_nth: nth,
                        boost_fps: want_fps,
                        hd_tier: want_hd,
                    },
                );
                (rx, viewers, online, stop, Some(want_fps), Some(want_hd))
            }
        };

        // 操控自動提幀 ＋ 統一管理真高清畫布放大（每次 await 後皆驗 stop_flag 防切畫質互踩！）
        if need_boost_fps.is_some() || need_hd_apply.is_some() {
            let cdp_b = cdp.clone();
            let mgr_b = mgr.clone();
            tokio::spawn(async move {
                let port = 19200 + idx;
                if stop_flag.load(Ordering::SeqCst) || !BrowserManager::is_cdp_alive_async(port).await {
                    return;
                }
                if let Some(bfps) = need_boost_fps {
                    let normal_fps = {
                        let g = mgr_b.read().await;
                        g.configs.get(&idx).map(|c| c.fps).unwrap_or(10)
                    };
                    if stop_flag.load(Ordering::SeqCst) {
                        return;
                    }
                    let _ = cdp_b.set_fps(port, bfps.max(normal_fps)).await;
                }
                if let Some(tier) = need_hd_apply {
                    if stop_flag.load(Ordering::SeqCst) {
                        return;
                    }
                    cdp_b.apply_hd_tier(idx, tier).await;
                }
            });
        }

        ScreencastSubscription {
            idx,
            rx,
            online,
            hub: self.clone(),
            cdp,
            mgr,
            other_active_fn,
            viewers,
            released: false,
        }
    }
}

// ====== 內建 Cloudflare Tunnel 外網通道一鍵管理器（零黑框、自動擷取 https://xxx.trycloudflare.com）======

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TunnelSavedCfg {
    #[serde(default)]
    custom_url: String,
}

struct TunnelRuntime {
    child: Option<Child>,
    auto_url: String,
    custom_url: String,
    last_error: String,
}

pub struct TunnelManager {
    base_dir: PathBuf,
    cfg_path: PathBuf,
    inner: Arc<AsyncMutex<TunnelRuntime>>,
}

pub fn extract_trycloudflare_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let url: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.' | '-'))
        .collect();
    if url.ends_with(".trycloudflare.com") && url.len() > "https://a.trycloudflare.com".len() {
        Some(url)
    } else {
        None
    }
}

impl TunnelManager {
    pub fn load(base_dir: PathBuf) -> Self {
        let cfg_path = base_dir.join("fufu_tunnel.json");
        let saved: TunnelSavedCfg = fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            base_dir,
            cfg_path,
            inner: Arc::new(AsyncMutex::new(TunnelRuntime {
                child: None,
                auto_url: String::new(),
                custom_url: saved.custom_url,
                last_error: String::new(),
            })),
        }
    }

    pub fn cloudflared_path(&self) -> PathBuf {
        self.base_dir.join("bin").join("cloudflared.exe")
    }

    pub async fn status(&self) -> Value {
        let mut rt = self.inner.lock().await;
        let running = match rt.child.as_mut() {
            Some(c) => match c.try_wait() {
                Ok(None) => true,
                _ => {
                    rt.child = None;
                    rt.auto_url.clear();
                    false
                }
            },
            None => false,
        };
        let effective_url = if !rt.custom_url.trim().is_empty() {
            rt.custom_url.trim().trim_end_matches('/').to_string()
        } else if running && !rt.auto_url.is_empty() {
            rt.auto_url.clone()
        } else {
            String::new()
        };
        json!({
            "running": running,
            "auto_url": rt.auto_url,
            "custom_url": rt.custom_url,
            "effective_url": effective_url,
            "has_cloudflared": self.cloudflared_path().exists(),
            "last_error": rt.last_error,
        })
    }

    pub async fn set_custom_url(&self, url: String) -> Result<Value, String> {
        let clean = url.trim().trim_end_matches('/').to_string();
        if !clean.is_empty() && !clean.starts_with("https://") && !clean.starts_with("http://") {
            return Err("自訂網址須以 https:// 或 http:// 開頭（清空請留空）".to_string());
        }
        {
            let mut rt = self.inner.lock().await;
            rt.custom_url = clean.clone();
        }
        let saved = TunnelSavedCfg { custom_url: clean };
        if let Ok(txt) = serde_json::to_string_pretty(&saved) {
            let _ = winapi::atomic_write(&self.cfg_path, txt.as_bytes());
        }
        Ok(self.status().await)
    }

    pub async fn start(&self, local_port: u16) -> Result<Value, String> {
        let exe = self.cloudflared_path();
        if !exe.exists() {
            return Err(format!("找不到 {}", exe.display()));
        }
        {
            let mut rt = self.inner.lock().await;
            if let Some(c) = rt.child.as_mut() {
                if matches!(c.try_wait(), Ok(None)) {
                    drop(rt);
                    return Ok(self.status().await);
                }
            }
            rt.child = None;
            rt.auto_url.clear();
            rt.last_error.clear();

            let mut child = Command::new(&exe)
                .creation_flags(0x08000000)
                .args([
                    "tunnel",
                    "--url",
                    &format!("http://127.0.0.1:{}", local_port),
                    "--no-autoupdate",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("啟動 cloudflared 失敗: {}", e))?;

            if let Some(pid) = child.id() {
                winapi::assign_pid_to_kill_job(pid);
            }

            let stderr = child.stderr.take();
            rt.child = Some(child);

            if let Some(err_stream) = stderr {
                let inner_bg = self.inner.clone();
                tokio::spawn(async move {
                    let mut reader = BufReader::new(err_stream).lines();
                    while let Ok(Some(line)) = reader.next_line().await {
                        if let Some(url) = extract_trycloudflare_url(&line) {
                            let mut g = inner_bg.lock().await;
                            g.auto_url = url;
                            g.last_error.clear();
                        } else if line.contains("ERR ") || line.contains("failed to request quick Tunnel") {
                            let mut g = inner_bg.lock().await;
                            if g.auto_url.is_empty() {
                                g.last_error = line.chars().take(160).collect();
                            }
                        }
                    }
                });
            }
        }

        // 等待最多 8 秒取得 trycloudflare 公開網址
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let ready = {
                let rt = self.inner.lock().await;
                !rt.auto_url.is_empty() || !rt.last_error.is_empty()
            };
            if ready {
                break;
            }
        }
        Ok(self.status().await)
    }

    pub async fn stop(&self) {
        let mut rt = self.inner.lock().await;
        if let Some(mut c) = rt.child.take() {
            let _ = c.kill().await;
        }
        rt.auto_url.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_share_lifecycle_and_strict_isolation() {
        let tmp = std::env::temp_dir().join(format!("fufu_share_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mgr = ShareManager::load(tmp.clone());
        // 1. 建立 1 小時限時入場碼小房間（#034, #035）
        let (link, pin1_opt) = mgr
            .create("小明專用".into(), vec![35, 34, 34], true, false, true, "timed".into(), String::new(), 60, 24)
            .await
            .unwrap();
        let pin1 = pin1_opt.expect("timed mode should issue 6-digit pin");
        assert_eq!(pin1.len(), 6);
        assert_eq!(link.allowed_ids, vec![34, 35]);
        assert!(link.token.len() >= 20);
        assert_ne!(link.passcode, pin1); // 必須經過 DPAPI 加密落盤
        assert!(link.is_join_window_open(now_unix_secs()));

        // 1b. 1 小時視窗內：沒 Cookie 被擋、錯密碼被擋、對密碼簽發 Cookie 放行
        assert!(!ShareManager::is_cookie_authorized(&link, None));
        assert!(mgr.unlock_with_passcode(&link.token, "000000", false).await.is_err());
        let set_cookie = mgr.unlock_with_passcode(&link.token, &pin1, true).await.unwrap();
        assert!(set_cookie.contains("Secure"));
        let cookie_kv = set_cookie.split(';').next().unwrap();
        assert!(ShareManager::is_cookie_authorized(&link, Some(cookie_kv)));

        // 1c. 關閉敲門視窗（不踢舊客）：已入場 Cookie 仍有效，但新裝置連舊正確密碼都不給進！
        let closed = mgr.close_join_window(&link.token, false).await.unwrap();
        assert!(!closed.is_join_window_open(now_unix_secs()));
        assert!(ShareManager::is_cookie_authorized(&closed, Some(cookie_kv)));
        let err_closed = mgr.unlock_with_passcode(&link.token, &pin1, false).await.unwrap_err();
        assert!(err_closed.contains("門已關閉"));

        // 1d. 房主再發一組全新 1 小時入場碼：新碼有效、舊碼失效、原本已進房的朋友不受影響
        let (pin2, _exp2, reopened) = mgr.issue_timed_pin(&link.token, 60, false).await.unwrap();
        assert!(reopened.is_join_window_open(now_unix_secs()));
        assert!(ShareManager::is_cookie_authorized(&reopened, Some(cookie_kv)));
        assert!(mgr.unlock_with_passcode(&link.token, &pin2, false).await.is_ok());

        // 1e. 房主「關門並踢除所有已入場訪客」：舊 Cookie 瞬間作廢且門完全鎖死不給試！
        let kicked = mgr.close_join_window(&link.token, true).await.unwrap();
        assert!(!kicked.is_join_window_open(now_unix_secs()));
        assert!(!ShareManager::is_cookie_authorized(&kicked, Some(cookie_kv)));
        assert!(mgr.unlock_with_passcode(&link.token, &pin2, false).await.is_err());

        // 2. 授權台放行，未授權台 (#001, #025) 嚴格拒絕！
        assert!(mgr.validate(&link.token, Some(34), true).await.is_ok());
        assert!(mgr.validate(&link.token, Some(35), true).await.is_ok());
        assert!(mgr.validate(&link.token, Some(1), false).await.is_err());
        assert!(mgr.validate(&link.token, Some(25), true).await.is_err());

        // 3. 多台同步 & 腳本權限嚴格隔離測試
        assert!(mgr.validate_multi(&link.token, &[34, 35], true, false, true).await.is_ok());
        assert!(mgr.validate_multi(&link.token, &[34, 1], true, false, true).await.is_err());
        assert!(mgr.validate_multi(&link.token, &[34], true, true, false).await.is_err());

        // 4. 動態熱更新小房間：加入 37~40、開放腳本、改固定密碼 "1357"
        let upd = mgr
            .update(
                &link.token,
                Some("37-40同步小房".into()),
                Some(vec![37, 38, 39, 40]),
                None,
                Some(true),
                Some(true),
                Some("fixed".into()),
                Some("1357".into()),
            )
            .await
            .unwrap();
        assert_eq!(upd.allowed_ids, vec![37, 38, 39, 40]);
        let set_cookie2 = mgr.unlock_with_passcode(&link.token, "1357", false).await.unwrap();
        let cookie_kv2 = set_cookie2.split(';').next().unwrap();
        assert!(ShareManager::is_cookie_authorized(&upd, Some(cookie_kv2)));
        assert!(mgr.validate_multi(&link.token, &[37, 38, 39, 40], true, true, true).await.is_ok());
        assert!(mgr.validate(&link.token, Some(34), false).await.is_err());

        // 5. 僅觀戰連結（免密）：允許看畫面，嚴格拒絕操控！
        let (ro, _) = mgr
            .create("觀戰".into(), vec![34], false, false, false, "open".into(), String::new(), 60, 0)
            .await
            .unwrap();
        assert!(ShareManager::is_cookie_authorized(&ro, None));
        assert!(mgr.validate(&ro.token, Some(34), false).await.is_ok());
        assert!(mgr.validate(&ro.token, Some(34), true).await.is_err());

        // 6. 吊銷後立即失效！
        assert!(mgr.revoke(&link.token).await.unwrap());
        assert!(mgr.validate(&link.token, Some(37), false).await.is_err());

        // 7. 過期連結拒絕
        let mut expired_link = ro.clone();
        expired_link.token = "ExpiredToken123456789012".into();
        expired_link.expires_at = 1;
        mgr.links.write().await.push(expired_link.clone());
        assert!(mgr.validate(&expired_link.token, Some(34), false).await.is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_extract_trycloudflare_url() {
        let sample = "2026-11-28T14:55:01Z INF |  https://gentle-fox-1234.trycloudflare.com  |";
        assert_eq!(
            extract_trycloudflare_url(sample),
            Some("https://gentle-fox-1234.trycloudflare.com".to_string())
        );
        assert_eq!(extract_trycloudflare_url("no url here"), None);
    }

    #[test]
    fn test_encode_ws_binary_frame() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
        let pkt = encode_ws_binary_frame(0.88043, &jpeg);
        assert_eq!(pkt.len(), 8 + jpeg.len());
        let ratio = f64::from_le_bytes(pkt[0..8].try_into().unwrap());
        assert!((ratio - 0.88043).abs() < 1e-12);
        assert_eq!(&pkt[8..], jpeg.as_slice());
    }
}
