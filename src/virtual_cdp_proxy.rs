//! virtual_cdp_proxy.rs —— 🦊 芙芙多開器 v4.0 階段 2-4 虛擬 CDP 埠相容層
//!
//! 當多台遊戲視窗（例如 IP1 的 #001~#005）共享同一顆純淨 Chromium 行程（內部真實 CDP 埠 :19901）時，
//! 本模組在 `127.0.0.1:(19200 + idx)` 為每台開一個極輕量虛擬 CDP HTTP + WebSocket 代理：
//! - `GET /json` & `/json/list`：只露出屬於本台 `browserContextId` 的頂層頁與遊戲 iframe，並將 WS URL 改寫指向本虛擬埠。
//! - `GET /json/version`：將瀏覽器 WS URL 改寫指向本虛擬埠 `/devtools/browser`。
//! - `WS /devtools/page/*`：0 損耗透明雙向轉發，自動化腳本 (`bridge.py`)、抓函數、抓節點、DevTools 抓 WebSocket 封包 100% 原樣相容！
//! - `WS /devtools/browser`：透明轉發，僅過濾 `Target.getTargets` / `Target.*` 事件只露出本台 targets，並將 `Browser.close` 安全轉為只關本台分頁！

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, RwLock};
use tokio::time::{timeout, Duration, Instant};

/// 單池共享 Target 清單快取（每池 1.5 秒內只向 Chromium 查一次，25 台共享探活暴減 90%+ 短命連線！）
static POOL_TARGETS_CACHE: OnceLock<Mutex<HashMap<u16, (Instant, Vec<Value>)>>> = OnceLock::new();

fn pool_cache() -> &'static Mutex<HashMap<u16, (Instant, Vec<Value>)>> {
    POOL_TARGETS_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn invalidate_pool_cache(pool_port: u16) {
    pool_cache().lock().await.remove(&pool_port);
}

/// 只允許非網頁來源（本機 CLI／Python／DevTools／擴充）連虛擬 CDP。
/// 一般 http(s) 網頁的 WebSocket 會帶 Origin；直接拒絕，阻擋惡意網頁跨站操控。
fn origin_is_allowed(origin: &str) -> bool {
    if origin.is_empty()
        || origin.starts_with("devtools://")
        || origin.starts_with("chrome-extension://")
    {
        return true;
    }
    // 保留本機 CDP client（Python websocket-client 等）可能送出的 loopback Origin；
    // 公開網頁的 http(s) Origin 一律拒絕。
    let low = origin.to_ascii_lowercase();
    low.starts_with("http://127.0.0.1:")
        || low.starts_with("http://localhost:")
        || low.starts_with("http://[::1]:")
}
use tokio_tungstenite::{
    connect_async,
    tungstenite::{protocol::Role, Message},
    WebSocketStream,
};

struct VirtualSlot {
    idx: u16,
    pool_port: u16,
    virtual_port: u16,
    stop: Arc<AtomicBool>,
    /// 快取已解析的 `(browserContextId, page_target_id)`
    binding: RwLock<Option<(String, String)>>,
}

pub struct VirtualCdpHub {
    slots: Mutex<HashMap<u16, Arc<VirtualSlot>>>,
}

impl VirtualCdpHub {
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// 查詢台號是否正在由虛擬 CDP 代理（分組共享 GPU 池模式）託管，回傳其真實池埠
    #[allow(dead_code)]
    pub async fn pool_port_of(&self, idx: u16) -> Option<u16> {
        let map = self.slots.lock().await;
        map.get(&idx)
            .filter(|s| !s.stop.load(Ordering::SeqCst))
            .map(|s| s.pool_port)
    }

    /// 確保 `127.0.0.1:(19200 + idx)` 虛擬 CDP 代理已綁定並導向 `pool_port`
    pub async fn ensure_virtual_port(&self, idx: u16, pool_port: u16) -> Result<(), String> {
        let virtual_port = 19200 + idx;
        let need_wake = {
            let map = self.slots.lock().await;
            if let Some(old) = map.get(&idx) {
                if !old.stop.load(Ordering::SeqCst) && old.pool_port == pool_port {
                    return Ok(());
                }
                old.stop.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if need_wake {
            // 主動喚醒舊 listener 退出 accept() 釋放埠口，杜絕換池時 AddrInUse！
            let _ = TcpStream::connect(("127.0.0.1", virtual_port)).await;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        let listener = TcpListener::bind(("127.0.0.1", virtual_port))
            .await
            .map_err(|e| format!("虛擬 CDP 埠 {} 綁定失敗: {}", virtual_port, e))?;

        let slot = Arc::new(VirtualSlot {
            idx,
            pool_port,
            virtual_port,
            stop: Arc::new(AtomicBool::new(false)),
            binding: RwLock::new(None),
        });
        {
            let mut map = self.slots.lock().await;
            map.insert(idx, slot.clone());
        }
        invalidate_pool_cache(pool_port).await;

        tokio::spawn(async move {
            run_virtual_listener(listener, slot).await;
        });
        Ok(())
    }

    /// 即使重啟核心後 `slots` 無紀錄，也直接透過真實池埠優雅只關指定台號分頁（嚴防誤砍整池 5 台！）
    pub async fn close_target_by_pool(pool_port: u16, idx: u16) -> bool {
        invalidate_pool_cache(pool_port).await;
        let targets = match fetch_pool_targets_uncached(pool_port).await {
            Ok(t) => t,
            Err(_) => return false,
        };
        for t in &targets {
            if matches_page_for_idx(t, idx) {
                if let Some(tid) = t.get("targetId").and_then(Value::as_str) {
                    let ctx = t.get("browserContextId").and_then(Value::as_str);
                    let ok = close_pool_target(pool_port, tid, ctx).await.is_ok();
                    invalidate_pool_cache(pool_port).await;
                    return ok;
                }
            }
        }
        false
    }

    /// 優雅關閉分組池中的單一台號（透過 `Target.closeTarget` 只關該台分頁，絕不連坐同池其他台！若全池已無頁才關閉整個池行程）
    pub async fn close_pooled_instance(&self, idx: u16) -> bool {
        let slot = {
            let mut map = self.slots.lock().await;
            map.remove(&idx)
        };
        let slot = match slot {
            Some(s) => s,
            None => return false,
        };
        slot.stop.store(true, Ordering::SeqCst);
        invalidate_pool_cache(slot.pool_port).await;

        // 透過真實池 browser WS 只關掉屬於本台的 page target（強制繞過快取確保新開 1.5s 內也能關掉！）
        let closed = if let Ok((ctx_id, page_tid)) = resolve_slot_binding_fresh(&slot).await {
            let ok = close_pool_target(slot.pool_port, &page_tid, Some(&ctx_id)).await.is_ok();
            invalidate_pool_cache(slot.pool_port).await;
            ok
        } else {
            // 若池本身已經不在，代表整池已關閉，直接算成功；否則回 false 讓上層 close_target_by_pool 再兜底一次
            fetch_pool_targets_uncached(slot.pool_port).await.is_err()
        };
        // 解除虛擬埠監聽（喚醒 accept 迴圈立即退出）
        let _ = TcpStream::connect(("127.0.0.1", slot.virtual_port)).await;
        closed
    }

    pub async fn stop_all(&self) {
        let slots: Vec<Arc<VirtualSlot>> = {
            let mut map = self.slots.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for s in slots {
            s.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(("127.0.0.1", s.virtual_port)).await;
        }
    }
}

/// 透過真實池 CDP 取得全部 targetInfos（含 `browserContextId`，帶 1.5 秒單池共享快取避免 25 台各自狂開連線！）
async fn fetch_pool_targets(pool_port: u16) -> Result<Vec<Value>, String> {
    {
        let cache = pool_cache().lock().await;
        if let Some((ts, cached)) = cache.get(&pool_port) {
            if ts.elapsed() < Duration::from_millis(1500) {
                return Ok(cached.clone());
            }
        }
    }
    let fresh = fetch_pool_targets_uncached(pool_port).await?;
    {
        let mut cache = pool_cache().lock().await;
        cache.insert(pool_port, (Instant::now(), fresh.clone()));
    }
    Ok(fresh)
}

async fn fetch_pool_targets_uncached(pool_port: u16) -> Result<Vec<Value>, String> {
    let ver = http_get_json(pool_port, "/json/version").await?;
    let ws_url = ver
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "pool missing ws url".to_string())?;
    let (mut ws, _) = timeout(Duration::from_secs(3), connect_async(ws_url))
        .await
        .map_err(|_| "pool ws timeout".to_string())?
        .map_err(|e| e.to_string())?;
    ws.send(Message::Text(
        json!({"id": 1, "method": "Target.getTargets", "params": {}}).to_string(),
    ))
    .await
    .map_err(|e| e.to_string())?;
    let res = timeout(Duration::from_secs(3), async {
        while let Some(Ok(Message::Text(txt))) = ws.next().await {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v.get("id").and_then(Value::as_u64) == Some(1) {
                    return Ok(v
                        .pointer("/result/targetInfos")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default());
                }
            }
        }
        Err("no targetInfos".to_string())
    })
    .await
    .map_err(|_| "getTargets timeout".to_string())??;
    let _ = ws.close(None).await;
    Ok(res)
}

/// 判斷某個 page target 是否屬於指定台號 `#idx`（依啟動 URL `#fufu_idx=N` 或鎖定標題 `[#NNN`）
pub fn matches_page_for_idx(target: &Value, idx: u16) -> bool {
    if target.get("type").and_then(Value::as_str) != Some("page") {
        return false;
    }
    let title = target.get("title").and_then(Value::as_str).unwrap_or("");
    if title.contains("芙芙工具面板") || title.contains("芙芙多開器") {
        return false;
    }
    let tag_prefix = format!("[#{:03}", idx);
    if title.starts_with(&tag_prefix) {
        return true;
    }
    let url = target.get("url").and_then(Value::as_str).unwrap_or("");
    let key = format!("fufu_idx={}", idx);
    if let Some(pos) = url.find(&key) {
        let after = &url[pos + key.len()..];
        let next_ch = after.chars().next();
        if next_ch.map(|c| !c.is_ascii_digit()).unwrap_or(true) {
            return true;
        }
    }
    false
}

/// 依 `browserContextId` 過濾出僅屬於本台 `idx` 的全部 targets（頂層頁＋跨網域遊戲 iframe，絕不外洩同池其他台！）
pub fn filter_targets_for_context(
    targets: &[Value],
    ctx_id: Option<&str>,
    idx: u16,
) -> Vec<Value> {
    let mut resolved_ctx = ctx_id.map(|s| s.to_string());
    if resolved_ctx.is_none() {
        for t in targets {
            if matches_page_for_idx(t, idx) {
                if let Some(c) = t.get("browserContextId").and_then(Value::as_str) {
                    resolved_ctx = Some(c.to_string());
                    break;
                }
            }
        }
    }
    match resolved_ctx {
        Some(cid) => targets
            .iter()
            .filter(|t| {
                let tc = t.get("browserContextId").and_then(Value::as_str);
                let title = t.get("title").and_then(Value::as_str).unwrap_or("");
                tc == Some(cid.as_str())
                    && !title.contains("芙芙工具面板")
                    && !title.contains("芙芙多開器")
            })
            .cloned()
            .collect(),
        None => targets
            .iter()
            .filter(|t| matches_page_for_idx(t, idx))
            .cloned()
            .collect(),
    }
}

/// 改寫 `/json` 或 `/json/version` 裡的 `webSocketDebuggerUrl` 指向虛擬埠 `127.0.0.1:<virtual_port>`
pub fn rewrite_ws_urls(val: &mut Value, pool_port: u16, virtual_port: u16, browser_only: bool) {
    let from = format!("127.0.0.1:{}", pool_port);
    let to = format!("127.0.0.1:{}", virtual_port);
    match val {
        Value::Object(map) => {
            if browser_only {
                if map.contains_key("webSocketDebuggerUrl") {
                    map.insert(
                        "webSocketDebuggerUrl".to_string(),
                        json!(format!("ws://127.0.0.1:{}/devtools/browser", virtual_port)),
                    );
                }
            } else {
                for key in ["webSocketDebuggerUrl", "devtoolsFrontendUrl"] {
                    if let Some(Value::String(s)) = map.get_mut(key) {
                        *s = s.replace(&from, &to);
                    }
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                rewrite_ws_urls(item, pool_port, virtual_port, false);
            }
        }
        _ => {}
    }
}

async fn resolve_slot_binding(slot: &VirtualSlot) -> Result<(String, String), String> {
    let targets = fetch_pool_targets(slot.pool_port).await?;
    if let Ok(hit) = resolve_slot_binding_from_targets(slot, &targets).await {
        return Ok(hit);
    }
    // 命中不到時自動繞過 1.5s 快取重抓一次，避免剛開新台或重整後誤判找不到！
    resolve_slot_binding_fresh(slot).await
}

async fn resolve_slot_binding_fresh(slot: &VirtualSlot) -> Result<(String, String), String> {
    let fresh = fetch_pool_targets_uncached(slot.pool_port).await?;
    {
        let mut cache = pool_cache().lock().await;
        cache.insert(slot.pool_port, (Instant::now(), fresh.clone()));
    }
    resolve_slot_binding_from_targets(slot, &fresh).await
}

async fn resolve_slot_binding_from_targets(
    slot: &VirtualSlot,
    targets: &[Value],
) -> Result<(String, String), String> {
    // 1. 先檢查快取的 (ctx_id, page_tid) 是否仍有遊戲主頁存活（嚴格排除芙芙工具面板與多開器，避免手動關遊戲窗被面板鎖死！）
    if let Some((cached_ctx, cached_tid)) = slot.binding.read().await.clone() {
        let alive_page = targets.iter().find(|t| {
            let title = t.get("title").and_then(Value::as_str).unwrap_or("");
            t.get("type").and_then(Value::as_str) == Some("page")
                && t.get("browserContextId").and_then(Value::as_str) == Some(cached_ctx.as_str())
                && !title.contains("芙芙工具面板")
                && !title.contains("芙芙多開器")
        });
        if let Some(pg) = alive_page {
            let cur_tid = pg
                .get("targetId")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .unwrap_or(cached_tid);
            return Ok((cached_ctx, cur_tid));
        }
    }
    // 2. 依 URL #fufu_idx=N 或標題 [#NNN 重新綁定
    for t in targets {
        if matches_page_for_idx(t, slot.idx) {
            let ctx = t
                .get("browserContextId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let tid = t
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !ctx.is_empty() && !tid.is_empty() {
                *slot.binding.write().await = Some((ctx.clone(), tid.clone()));
                return Ok((ctx, tid));
            }
        }
    }
    Err(format!("尚未在池埠 {} 找到台號 #{}", slot.pool_port, slot.idx))
}

async fn close_pool_target(
    pool_port: u16,
    page_tid: &str,
    ctx_id: Option<&str>,
) -> Result<(), String> {
    let ver = http_get_json(pool_port, "/json/version").await?;
    let ws_url = ver
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing ws url".to_string())?;
    let (mut ws, _) = timeout(Duration::from_secs(3), connect_async(ws_url))
        .await
        .map_err(|_| "ws timeout".to_string())?
        .map_err(|e| e.to_string())?;

    // 關閉該台所屬的 page target
    let _ = ws
        .send(Message::Text(
            json!({"id": 1, "method": "Target.closeTarget", "params": {"targetId": page_tid}})
                .to_string(),
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 檢查該池是否已經沒有任何其他遊戲視窗，若全部都關光了就乾淨結束整顆 Chromium 釋放 RAM！
    let _ = ws
        .send(Message::Text(
            json!({"id": 2, "method": "Target.getTargets", "params": {}}).to_string(),
        ))
        .await;
    let remaining_pages = timeout(Duration::from_secs(2), async {
        while let Some(Ok(Message::Text(txt))) = ws.next().await {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v.get("id").and_then(Value::as_u64) == Some(2) {
                    let arr = v
                        .pointer("/result/targetInfos")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let left = arr
                        .iter()
                        .filter(|t| {
                            t.get("type").and_then(Value::as_str) == Some("page")
                                && t.get("targetId").and_then(Value::as_str) != Some(page_tid)
                                && t.get("browserContextId").and_then(Value::as_str) != ctx_id
                        })
                        .count();
                    return left;
                }
            }
        }
        1usize
    })
    .await
    .unwrap_or(1);

    if remaining_pages == 0 {
        let _ = ws
            .send(Message::Text(
                json!({"id": 3, "method": "Browser.close", "params": {}}).to_string(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let _ = ws.close(None).await;
    Ok(())
}

async fn http_get_json(port: u16, path: &str) -> Result<Value, String> {
    let mut stream = timeout(Duration::from_secs(2), TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| e.to_string())?;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, port
    );
    stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = None;
    timeout(Duration::from_secs(2), async {
        loop {
            let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let head = String::from_utf8_lossy(&raw[..pos]);
                    for l in head.lines() {
                        if let Some((k, v)) = l.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                }
            }
            if let (Some(he), Some(cl)) = (header_end, content_len) {
                if raw.len() >= he + cl {
                    break;
                }
            }
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "read timeout".to_string())??;

    let body = match header_end {
        Some(he) => {
            let end = content_len.map(|cl| (he + cl).min(raw.len())).unwrap_or(raw.len());
            String::from_utf8_lossy(&raw[he..end]).to_string()
        }
        None => return Err("empty http resp".to_string()),
    };
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

async fn run_virtual_listener(listener: TcpListener, slot: Arc<VirtualSlot>) {
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    // 先消耗立即觸發的第一拍，避免剛開窗還沒建好分頁就被誤判
    tick.tick().await;
    let started_at = tokio::time::Instant::now();
    let mut miss_streak: u8 = 0;

    while !slot.stop.load(Ordering::SeqCst) {
        tokio::select! {
            accept_res = listener.accept() => {
                let (stream, _) = match accept_res {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                if slot.stop.load(Ordering::SeqCst) {
                    break;
                }
                let sc = slot.clone();
                tokio::spawn(async move {
                    handle_virtual_conn(stream, sc).await;
                });
            }
            _ = tick.tick() => {
                // 自動偵測「手動點遊戲視窗右上角 X 關閉」或「整池 Chromium 已退出」，立即自清釋放虛擬埠！
                let has_binding = slot.binding.read().await.is_some();
                if !has_binding && started_at.elapsed() < Duration::from_secs(12) {
                    let _ = resolve_slot_binding(&slot).await;
                    continue;
                }
                match resolve_slot_binding(&slot).await {
                    Ok(_) => {
                        miss_streak = 0;
                    }
                    Err(_) => {
                        miss_streak = miss_streak.saturating_add(1);
                        if miss_streak >= 2 {
                            slot.stop.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn send_http_json(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

async fn handle_virtual_conn(mut client: TcpStream, slot: Arc<VirtualSlot>) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        match timeout(Duration::from_secs(4), client.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 16384 {
                    return;
                }
            }
        }
    };

    let head = String::from_utf8_lossy(&buf[..head_end]);
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let _method = parts.next().unwrap_or("GET");
    let raw_path = parts.next().unwrap_or("/");
    // 剝離查詢參數（例如 /json/list?t=1），避免客戶端帶 query 時誤回 404
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut is_ws = false;
    let mut ws_key = String::new();
    let mut host = String::new();
    let mut origin = String::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.trim().eq_ignore_ascii_case("upgrade")
                && v.trim().eq_ignore_ascii_case("websocket")
            {
                is_ws = true;
            } else if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                ws_key = v.trim().to_string();
            } else if k.trim().eq_ignore_ascii_case("host") {
                host = v.trim().to_string();
            } else if k.trim().eq_ignore_ascii_case("origin") {
                origin = v.trim().to_string();
            }
        }
    }

    // P0 修補：虛擬 CDP 埠只給本機程式使用；擋 DNS rebinding（Host）與一般網頁（Origin）。
    let expected_hosts = [
        format!("127.0.0.1:{}", slot.virtual_port),
        format!("localhost:{}", slot.virtual_port),
        format!("[::1]:{}", slot.virtual_port),
    ];
    let host_ok = expected_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&host));
    if !host_ok || !origin_is_allowed(&origin) {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }

    // 1. WebSocket 代理（/devtools/browser 或 /devtools/page/<tid>）
    if is_ws && !ws_key.is_empty() {
        let is_browser_ws = path == "/devtools/browser" || path.starts_with("/devtools/browser/");
        // 安全防跨台：page WS 必須明確指向本台 context 的 target；任何查不到／查詢失敗一律 fail closed。
        if !is_browser_ws {
            let req_tid = match path.strip_prefix("/devtools/page/") {
                Some(t) if !t.is_empty() && !t.contains('/') => t,
                _ => {
                    let _ = client
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
            };
            let (my_ctx, _) = match resolve_slot_binding(&slot).await {
                Ok(v) => v,
                Err(_) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
            };
            let mut allowed = match fetch_pool_targets(slot.pool_port).await {
                Ok(all_t) => filter_targets_for_context(&all_t, Some(&my_ctx), slot.idx)
                    .iter()
                    .any(|t| t.get("targetId").and_then(Value::as_str) == Some(req_tid)),
                Err(_) => {
                    let _ = client
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
            };
            if !allowed {
                match fetch_pool_targets_uncached(slot.pool_port).await {
                    Ok(fresh_t) => {
                        pool_cache()
                            .lock()
                            .await
                            .insert(slot.pool_port, (Instant::now(), fresh_t.clone()));
                        allowed = filter_targets_for_context(&fresh_t, Some(&my_ctx), slot.idx)
                            .iter()
                            .any(|t| t.get("targetId").and_then(Value::as_str) == Some(req_tid));
                    }
                    Err(_) => {
                        let _ = client
                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return;
                    }
                }
            }
            if !allowed {
                let _ = client
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return;
            }
        }

        let upstream_url = if is_browser_ws {
            match http_get_json(slot.pool_port, "/json/version").await {
                Ok(v) => match v.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                    Some(u) => u.to_string(),
                    None => return,
                },
                Err(_) => return,
            }
        } else {
            format!("ws://127.0.0.1:{}{}", slot.pool_port, raw_path)
        };

        let (up_ws, _) = match timeout(Duration::from_secs(4), connect_async(&upstream_url)).await {
            Ok(Ok(pair)) => pair,
            _ => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                    .await;
                return;
            }
        };

        // 完成對本機 client 的 RFC 6455 WebSocket 握手
        let mut hasher = Sha1::new();
        hasher.update(ws_key.as_bytes());
        hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let handshake = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept
        );
        if client.write_all(handshake.as_bytes()).await.is_err() {
            return;
        }
        let client_ws = WebSocketStream::from_raw_socket(client, Role::Server, None).await;

        if is_browser_ws {
            proxy_browser_ws(client_ws, up_ws, slot).await;
        } else {
            proxy_transparent_ws(client_ws, up_ws).await;
        }
        return;
    }

    // 2. HTTP JSON 端點（/json/version, /json, /json/list）
    if path == "/json/version" {
        match http_get_json(slot.pool_port, "/json/version").await {
            Ok(mut v) => {
                rewrite_ws_urls(&mut v, slot.pool_port, slot.virtual_port, true);
                send_http_json(&mut client, "200 OK", &v.to_string()).await;
            }
            Err(_) => send_http_json(&mut client, "502 Bad Gateway", "{}").await,
        }
        return;
    }

    if path == "/json" || path == "/json/list" {
        let binding = resolve_slot_binding(&slot).await.ok();
        let all_pool_targets = fetch_pool_targets(slot.pool_port).await.unwrap_or_default();
        let mut allowed_tids: HashSet<String> = filter_targets_for_context(
            &all_pool_targets,
            binding.as_ref().map(|(c, _)| c.as_str()),
            slot.idx,
        )
        .into_iter()
        .filter_map(|t| t.get("targetId").and_then(Value::as_str).map(|s| s.to_string()))
        .collect();
        // 若快取查出為空，強制無快取刷新一次，避免新開分頁或新遊戲 iframe 在 1.5s 內誤回 []！
        if allowed_tids.is_empty() {
            if let Ok(fresh_t) = fetch_pool_targets_uncached(slot.pool_port).await {
                pool_cache()
                    .lock()
                    .await
                    .insert(slot.pool_port, (Instant::now(), fresh_t.clone()));
                allowed_tids = filter_targets_for_context(
                    &fresh_t,
                    binding.as_ref().map(|(c, _)| c.as_str()),
                    slot.idx,
                )
                .into_iter()
                .filter_map(|t| t.get("targetId").and_then(Value::as_str).map(|s| s.to_string()))
                .collect();
            }
        }

        match http_get_json(slot.pool_port, "/json/list").await {
            Ok(Value::Array(items)) => {
                let mut filtered: Vec<Value> = items
                    .into_iter()
                    .filter(|item| {
                        item.get("id")
                            .and_then(Value::as_str)
                            .map(|id| allowed_tids.contains(id))
                            .unwrap_or(false)
                    })
                    .collect();
                let mut val = Value::Array(std::mem::take(&mut filtered));
                rewrite_ws_urls(&mut val, slot.pool_port, slot.virtual_port, false);
                send_http_json(&mut client, "200 OK", &val.to_string()).await;
            }
            _ => send_http_json(&mut client, "200 OK", "[]").await,
        }
        return;
    }

    send_http_json(&mut client, "404 Not Found", "{}").await;
}

/// 單頁/遊戲 iframe 的零損耗透明 WebSocket 橋接（抓函數 / 抓節點 / 抓封包完全無改動透傳！斷線即刻 abort 另一側絕不洩漏連線）
async fn proxy_transparent_ws(
    client_ws: WebSocketStream<TcpStream>,
    up_ws: WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) {
    let (mut c_tx, mut c_rx) = client_ws.split();
    let (mut u_tx, mut u_rx) = up_ws.split();
    let mut t1 = tokio::spawn(async move {
        while let Some(Ok(msg)) = c_rx.next().await {
            // P0 修補：page WS 拒絕 Target.* / Browser.*。
            // 否則本機一個 client 連上 #001 後就能 Target.getTargets 看到同池其他台，
            // 再 Target.attachToTarget 直接操作 #002。
            if let Message::Text(ref txt) = msg {
                if let Ok(v) = serde_json::from_str::<Value>(txt) {
                    if let Some(method) = v.get("method").and_then(Value::as_str) {
                        if method.starts_with("Target.") || method.starts_with("Browser.") {
                            continue;
                        }
                    }
                }
            }
            if u_tx.send(msg).await.is_err() {
                break;
            }
        }
    });
    let mut t2 = tokio::spawn(async move {
        while let Some(Ok(msg)) = u_rx.next().await {
            // 上游若主動送 Target.* / Browser.* 事件，也不讓它穿到 page client。
            if let Message::Text(ref txt) = msg {
                if txt.contains("\"method\":\"Target.") || txt.contains("\"method\":\"Browser.") {
                    continue;
                }
            }
            if c_tx.send(msg).await.is_err() {
                break;
            }
        }
    });
    tokio::select! {
        _ = &mut t1 => { t2.abort(); }
        _ = &mut t2 => { t1.abort(); }
    }
}

/// 瀏覽器層 WS 智慧隔離代理：只過濾 `Target.getTargets` 與 `Target.*` 事件，防止跨台干擾，並攔截 `Browser.close` 不誤殺同池其他台！
async fn proxy_browser_ws(
    client_ws: WebSocketStream<TcpStream>,
    up_ws: WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    slot: Arc<VirtualSlot>,
) {
    let _ = resolve_slot_binding(&slot).await;
    let (mut c_tx, mut c_rx) = client_ws.split();
    let (mut u_tx, mut u_rx) = up_ws.split();

    let get_targets_ids = Arc::new(Mutex::new(HashSet::<u64>::new()));
    let gt_pending = Arc::new(AtomicUsize::new(0));
    let owned_sessions = Arc::new(Mutex::new(HashSet::<String>::new()));
    let owned_tids = Arc::new(Mutex::new(HashSet::<String>::new()));

    let gt_c = get_targets_ids.clone();
    let gtp_c = gt_pending.clone();
    let slot_c = slot.clone();
    let mut t_c2u = tokio::spawn(async move {
        while let Some(Ok(msg)) = c_rx.next().await {
            if let Message::Text(ref txt) = msg {
                // 零解析快路徑：跳過所有大包（如 Fetch.fulfillRequest 幾 MB Base64），只對 Target.* / Browser.close 解析 JSON！
                if txt.len() < 4096
                    && (txt.contains("\"Target.getTargets\"")
                        || txt.contains("\"Browser.close\"")
                        || txt.contains("\"Target.attachToTarget\"")
                        || txt.contains("\"Target.closeTarget\"")
                        || txt.contains("\"Target.activateTarget\""))
                {
                    if let Ok(v) = serde_json::from_str::<Value>(txt) {
                        let method = v.get("method").and_then(Value::as_str).unwrap_or("");
                        if method == "Target.getTargets" {
                            if let Some(id) = v.get("id").and_then(Value::as_u64) {
                                if gt_c.lock().await.insert(id) {
                                    gtp_c.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        } else if method == "Browser.close" {
                            // 保護同池其他台：將單台 Browser.close 改寫為只關閉本台分頁！
                            // 若 binding 查不到，fail closed（絕不把 Browser.close 原樣送給上游關掉整池）。
                            if let Ok((_, tid)) = resolve_slot_binding(&slot_c).await {
                                let id = v.get("id").and_then(Value::as_u64).unwrap_or(999999);
                                let safe = json!({
                                    "id": id,
                                    "method": "Target.closeTarget",
                                    "params": {"targetId": tid}
                                });
                                if u_tx.send(Message::Text(safe.to_string())).await.is_err() {
                                    break;
                                }
                            }
                            continue;
                        } else if matches!(
                            method,
                            "Target.attachToTarget" | "Target.closeTarget" | "Target.activateTarget"
                        ) {
                            // 只允許操作本台 context 內的 target；否則丟棄，避免跨實例 attach/close。
                            let tid = v
                                .pointer("/params/targetId")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let allowed = if tid.is_empty() {
                                false
                            } else {
                                match resolve_slot_binding(&slot_c).await {
                                    Ok((ctx, _)) => fetch_pool_targets(slot_c.pool_port)
                                        .await
                                        .ok()
                                        .map(|all| {
                                            filter_targets_for_context(&all, Some(&ctx), slot_c.idx)
                                                .iter()
                                                .any(|t| {
                                                    t.get("targetId").and_then(Value::as_str)
                                                        == Some(tid)
                                                })
                                        })
                                        .unwrap_or(false),
                                    Err(_) => false,
                                }
                            };
                            if !allowed {
                                continue;
                            }
                        }
                    }
                }
            }
            if u_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let gt_u = get_targets_ids.clone();
    let gtp_u = gt_pending.clone();
    let os_u = owned_sessions.clone();
    let ot_u = owned_tids.clone();
    let slot_u = slot.clone();
    let mut t_u2c = tokio::spawn(async move {
        while let Some(Ok(msg)) = u_rx.next().await {
            if let Message::Text(ref txt) = msg {
                // 零解析快路徑：僅在含 Target.* 事件、targetInfos 或有待覆 getTargets 回覆時才解析 JSON，其餘 99.9% 零拷貝直通！
                let need_parse = txt.contains("\"Target.")
                    || txt.contains("\"targetInfos\"")
                    || (gtp_u.load(Ordering::Relaxed) > 0 && txt.contains("\"id\":"));
                if need_parse {
                    if let Ok(mut v) = serde_json::from_str::<Value>(txt) {
                        // (A) 過濾 Target.getTargets 回傳結果，只留本台 browserContextId
                        if let Some(id) = v.get("id").and_then(Value::as_u64) {
                            if gt_u.lock().await.remove(&id) {
                                gtp_u.fetch_sub(1, Ordering::Relaxed);
                            if let Some(arr) = v
                                .pointer("/result/targetInfos")
                                .and_then(Value::as_array)
                                .cloned()
                            {
                                let cached_ctx =
                                    slot_u.binding.read().await.as_ref().map(|(c, _)| c.clone());
                                let filtered = filter_targets_for_context(
                                    &arr,
                                    cached_ctx.as_deref(),
                                    slot_u.idx,
                                );
                                // 順手刷新快取綁定
                                if cached_ctx.is_none() {
                                    if let Some(first) = filtered
                                        .iter()
                                        .find(|t| matches_page_for_idx(t, slot_u.idx))
                                    {
                                        if let (Some(c), Some(tid)) = (
                                            first.get("browserContextId").and_then(Value::as_str),
                                            first.get("targetId").and_then(Value::as_str),
                                        ) {
                                            *slot_u.binding.write().await =
                                                Some((c.to_string(), tid.to_string()));
                                        }
                                    }
                                }
                                if let Some(res) = v.get_mut("result").and_then(Value::as_object_mut)
                                {
                                    res.insert("targetInfos".to_string(), Value::Array(filtered));
                                }
                            }
                            if c_tx.send(Message::Text(v.to_string())).await.is_err() {
                                break;
                            }
                            continue;
                        }
                    }

                    // (B) 過濾 Target.* 事件，避免同池其他台的建立/附加/銷毀事件串進本台 Worker
                    let method = v.get("method").and_then(Value::as_str).unwrap_or("");
                    if matches!(
                        method,
                        "Target.targetCreated"
                            | "Target.targetInfoChanged"
                            | "Target.attachedToTarget"
                    ) {
                        let cached_ctx =
                            slot_u.binding.read().await.as_ref().map(|(c, _)| c.clone());
                        let tinfo = v.pointer("/params/targetInfo");
                        let belongs = match tinfo {
                            Some(ti) => {
                                let tctx = ti.get("browserContextId").and_then(Value::as_str);
                                match cached_ctx.as_deref() {
                                    Some(my_ctx) => tctx == Some(my_ctx),
                                    None => {
                                        if matches_page_for_idx(ti, slot_u.idx) {
                                            // P0-1 關鍵修補：一旦透過事件首次捕獲本台 page，立刻寫入 slot.binding，確保後續遊戲 iframe 絕不丟包！
                                            if let (Some(c), Some(tid)) = (
                                                tctx,
                                                ti.get("targetId").and_then(Value::as_str),
                                            ) {
                                                if !c.is_empty() && !tid.is_empty() {
                                                    *slot_u.binding.write().await =
                                                        Some((c.to_string(), tid.to_string()));
                                                }
                                            }
                                            true
                                        } else {
                                            false
                                        }
                                    }
                                }
                            }
                            None => false,
                        };
                        if !belongs {
                            continue;
                        }
                        if let Some(tid) = tinfo.and_then(|ti| ti.get("targetId")).and_then(Value::as_str) {
                            ot_u.lock().await.insert(tid.to_string());
                        }
                        if method == "Target.attachedToTarget" {
                            if let Some(sid) =
                                v.pointer("/params/sessionId").and_then(Value::as_str)
                            {
                                os_u.lock().await.insert(sid.to_string());
                            }
                        }
                    } else if method == "Target.targetDestroyed" {
                        if let Some(tid) = v.pointer("/params/targetId").and_then(Value::as_str) {
                            if !ot_u.lock().await.remove(tid) {
                                continue;
                            }
                        }
                    } else if method == "Target.detachedFromTarget" {
                        if let Some(sid) = v.pointer("/params/sessionId").and_then(Value::as_str) {
                            if !os_u.lock().await.remove(sid) {
                                continue;
                            }
                        }
                    }
                    }
                }
            }
            if c_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    tokio::select! {
        _ = &mut t_c2u => { t_u2c.abort(); }
        _ = &mut t_u2c => { t_c2u.abort(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_targets_by_context_isolation() {
        let targets = vec![
            json!({"targetId":"p1","type":"page","browserContextId":"CTX_1","title":"[#001 IP1] Fufu App","url":"https://app.example.com/#fufu_idx=1&fufu_wan=1"}),
            json!({"targetId":"f1","type":"iframe","browserContextId":"CTX_1","title":"Cocos","url":"https://cdn.example.com/h5/demo/index.html"}),
            json!({"targetId":"p2","type":"page","browserContextId":"CTX_2","title":"[#002 IP1] Fufu App","url":"https://app.example.com/#fufu_idx=2&fufu_wan=1"}),
            json!({"targetId":"f2","type":"iframe","browserContextId":"CTX_2","title":"Cocos","url":"https://cdn.example.com/h5/demo/index.html"}),
            json!({"targetId":"d1","type":"page","browserContextId":"CTX_1","title":"🦊 #001 芙芙工具面板","url":"http://127.0.0.1:19888/dock?idx=1"}),
        ];
        let only1 = filter_targets_for_context(&targets, None, 1);
        assert_eq!(only1.len(), 2);
        assert!(only1.iter().any(|t| t["targetId"] == "p1"));
        assert!(only1.iter().any(|t| t["targetId"] == "f1"));

        let only2 = filter_targets_for_context(&targets, None, 2);
        assert_eq!(only2.len(), 2);
        assert!(only2.iter().any(|t| t["targetId"] == "p2"));
        assert!(only2.iter().any(|t| t["targetId"] == "f2"));
    }

    #[test]
    fn test_rewrite_ws_urls() {
        let mut ver = json!({"webSocketDebuggerUrl": "ws://127.0.0.1:19901/devtools/browser/abc"});
        rewrite_ws_urls(&mut ver, 19901, 19201, true);
        assert_eq!(
            ver["webSocketDebuggerUrl"].as_str(),
            Some("ws://127.0.0.1:19201/devtools/browser")
        );

        let mut list = json!([
            {"id":"p1","webSocketDebuggerUrl":"ws://127.0.0.1:19901/devtools/page/p1"}
        ]);
        rewrite_ws_urls(&mut list, 19901, 19202, false);
        assert_eq!(
            list[0]["webSocketDebuggerUrl"].as_str(),
            Some("ws://127.0.0.1:19202/devtools/page/p1")
        );
    }

    #[test]
    fn test_matches_page_no_prefix_collision() {
        let t10 = json!({"type":"page","title":"Loading","url":"https://app.example.com/#fufu_idx=10&fufu_wan=2"});
        assert!(!matches_page_for_idx(&t10, 1));
        assert!(matches_page_for_idx(&t10, 10));
    }
}
