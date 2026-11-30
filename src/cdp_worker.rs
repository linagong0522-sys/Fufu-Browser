//! cdp_worker.rs —— 🦊 芙芙多開器 v4.0 獨立背景 CDP 事件引擎
//!
//! 單一輕量背景 WebSocket 連線（不與 `cdp.rs` 短指令互搶鎖），同時負責：
//! 1. **2-2 共用遊戲靜態資源快取（`AssetCache`）**：透過 CDP `Fetch` 攔截白名單靜態資源（`.fui/.atlas/.png/.js/...`），
//!    命中即從本機 SSD 共用快取 0 延遲直返，未命中則放行並在回應完成後背景落盤共用（嚴格跳過動態簽章/登入/紅包！）。
//! 2. **2-3 Zero-Extension 無擴充注入（`cdp_inject`）**：在純淨 Chromium 模式下，以隔離世界 `Runtime.addBinding`
//!    完全取代 `fufu_ext` 擴充（防休眠鎖幀＋滑鼠轉觸控橋＋右側 44px 掛件欄），永絕瀏覽器封殺擴充！

use crate::asset_cache::AssetCache;
use crate::cdp::CdpPool;
use crate::cdp_inject::{self, BindingCall, TouchGesture};
use crate::ldrecord::LdRecordPlayer;
use crate::manager::BrowserManager;
use crate::recorder::Recorder;
use crate::scripts::ScriptRunner;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio::time::{sleep, timeout, Duration};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// 只攔截純靜態副檔名的 Fetch Pattern（絕不觸碰動態 HTML / 登入 / 紅包 API！）
/// Host 由 `FUFU_ASSET_HOSTS`（逗號分隔）設定；未設定時不快取，避免寫死特定 CDN。
fn cache_fetch_patterns() -> Vec<String> {
    let hosts = std::env::var("FUFU_ASSET_HOSTS").unwrap_or_default();
    let exts = [
        "png", "jpg", "jpeg", "webp", "atlas", "fui", "bin", "js", "mp3", "ogg", "wasm",
    ];
    hosts
        .split(',')
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .flat_map(|h| {
            let host = h.to_string();
            exts.iter()
                .map(move |e| format!("*://{}/*.{}*", host, e))
        })
        .collect()
}

#[derive(Clone)]
pub struct WorkerRuntimeConfig {
    pub idx: u16,
    pub wan: u16,
    pub fps: u16,
    pub layout_mode: String,
    pub enable_cache: bool,
    pub enable_zero_ext: bool,
    pub web_port: u16,
}

pub struct CdpWorkerPool {
    workers: Mutex<HashMap<u16, Arc<AtomicBool>>>,
    cache: Arc<AssetCache>,
    cdp: Arc<CdpPool>,
    rec: Arc<Recorder>,
    ldrec: Arc<LdRecordPlayer>,
    scripts: Arc<ScriptRunner>,
    mgr: Arc<RwLock<BrowserManager>>,
    sync_map: Arc<RwLock<HashMap<u16, Vec<u16>>>>,
}

impl CdpWorkerPool {
    pub fn new(
        cache: Arc<AssetCache>,
        cdp: Arc<CdpPool>,
        rec: Arc<Recorder>,
        ldrec: Arc<LdRecordPlayer>,
        scripts: Arc<ScriptRunner>,
        mgr: Arc<RwLock<BrowserManager>>,
        sync_map: Arc<RwLock<HashMap<u16, Vec<u16>>>>,
    ) -> Self {
        Self {
            workers: Mutex::new(HashMap::new()),
            cache,
            cdp,
            rec,
            ldrec,
            scripts,
            mgr,
            sync_map,
        }
    }

    /// 確保指定台號已掛上獨立背景事件 Worker（若已在跑則不重複開）
    pub async fn ensure_worker(&self, cfg: WorkerRuntimeConfig) {
        let mut map = self.workers.lock().await;
        if let Some(flag) = map.get(&cfg.idx) {
            if !flag.load(Ordering::SeqCst) {
                return;
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        map.insert(cfg.idx, stop.clone());
        drop(map);

        let cache = self.cache.clone();
        let cdp = self.cdp.clone();
        let rec = self.rec.clone();
        let ldrec = self.ldrec.clone();
        let scripts = self.scripts.clone();
        let mgr = self.mgr.clone();
        let sync_map = self.sync_map.clone();
        tokio::spawn(async move {
            run_worker_loop(cfg, stop, cache, cdp, rec, ldrec, scripts, mgr, sync_map).await;
        });
    }

    pub async fn stop_worker(&self, idx: u16) {
        let mut map = self.workers.lock().await;
        if let Some(flag) = map.remove(&idx) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub async fn active_count(&self) -> usize {
        let map = self.workers.lock().await;
        map.values().filter(|f| !f.load(Ordering::SeqCst)).count()
    }
}

async fn get_browser_ws_url(port: u16) -> Result<String, String> {
    let mut stream = timeout(Duration::from_secs(2), TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| "timeout".to_string())?
        .map_err(|e| e.to_string())?;
    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        port
    );
    stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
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
                    for ln in head.lines() {
                        if let Some((k, v)) = ln.split_once(':') {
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
        None => return Err("no body".to_string()),
    };
    let v: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    v.get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| "missing ws url".to_string())
}

/// 呼叫本機 Axum HTTP API（供 Zero-Extension 掛件欄 Binding 轉發白名單 API 使用）
async fn call_local_api(
    web_port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, String> {
    let mut stream = timeout(Duration::from_secs(4), TcpStream::connect(("127.0.0.1", web_port)))
        .await
        .map_err(|_| "local api timeout".to_string())?
        .map_err(|e| e.to_string())?;
    let payload = if method == "POST" {
        serde_json::to_string(body.unwrap_or(&json!({}))).unwrap_or_else(|_| "{}".to_string())
    } else {
        String::new()
    };
    let req = if method == "POST" {
        format!(
            "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Fufu-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            path, web_port, payload.len(), payload
        )
    } else {
        format!(
            "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Fufu-CSRF: 1\r\nConnection: close\r\n\r\n",
            path, web_port
        )
    };
    stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    timeout(Duration::from_secs(6), stream.read_to_end(&mut raw))
        .await
        .map_err(|_| "local api read timeout".to_string())?
        .map_err(|e| e.to_string())?;
    let pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "invalid http resp".to_string())?;
    let body_str = String::from_utf8_lossy(&raw[pos + 4..]);
    serde_json::from_str(&body_str).map_err(|e| format!("json err: {}", e))
}

fn build_fetch_enable_params() -> Value {
    let raw = cache_fetch_patterns();
    let mut patterns = Vec::with_capacity(raw.len() * 2);
    for p in raw {
        patterns.push(json!({"urlPattern": p, "requestStage": "Request"}));
        patterns.push(json!({"urlPattern": p, "requestStage": "Response"}));
    }
    json!({"patterns": patterns})
}

fn guess_content_type(url: &str) -> &'static str {
    let clean = url.split(['?', '#']).next().unwrap_or("");
    match clean.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// P0-8 安全檢驗：確保掛件欄 API 只能存取本台 `cfg_idx` 自己的帳密與狀態，嚴禁跨台偷讀他台 DPAPI 帳密！
fn is_api_scoped_to_idx(path: &str, body: Option<&Value>, cfg_idx: u16) -> bool {
    if let Some(rest) = path.strip_prefix("/api/account/") {
        return rest.parse::<u16>().ok() == Some(cfg_idx);
    }
    if path == "/api/account" {
        return body
            .and_then(|b| b.get("idx"))
            .and_then(Value::as_u64)
            .map(|v| v == cfg_idx as u64)
            .unwrap_or(false);
    }
    if let Some(rest) = path.strip_prefix("/api/dock/status/") {
        return rest.parse::<u16>().ok() == Some(cfg_idx);
    }
    true
}

async fn run_worker_loop(
    cfg: WorkerRuntimeConfig,
    stop: Arc<AtomicBool>,
    cache: Arc<AssetCache>,
    cdp: Arc<CdpPool>,
    rec: Arc<Recorder>,
    ldrec: Arc<LdRecordPlayer>,
    scripts: Arc<ScriptRunner>,
    mgr: Arc<RwLock<BrowserManager>>,
    sync_map: Arc<RwLock<HashMap<u16, Vec<u16>>>>,
) {
    let port = 19200 + cfg.idx;
    let ws_url = match get_browser_ws_url(port).await {
        Ok(u) => u,
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            return;
        }
    };
    let (ws, _) = match timeout(Duration::from_secs(4), connect_async(&ws_url)).await {
        Ok(Ok(pair)) => pair,
        _ => {
            stop.store(true, Ordering::SeqCst);
            return;
        }
    };

    let (mut sink, mut stream) = ws.split();
    let next_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // 獨立寫入任務（確保任何背景非同步任務都能安全無阻塞地送回 CDP 指令）
    let writer = tokio::spawn(async move {
        while let Some(txt) = rx.recv().await {
            if sink.send(Message::Text(txt)).await.is_err() {
                break;
            }
        }
    });

    let send_cmd = {
        let tx = tx.clone();
        let next_id = next_id.clone();
        move |method: &str, params: Value, sid: Option<&str>| -> u64 {
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            let mut msg = json!({"id": id, "method": method, "params": params});
            if let Some(s) = sid {
                msg["sessionId"] = json!(s);
            }
            let _ = tx.send(msg.to_string());
            id
        }
    };

    // 追蹤待取回應體的 Fetch 請求：cmd_id -> (session_id, request_id, url, content_type)
    let mut pending_body: HashMap<u64, (String, String, String, String)> = HashMap::new();
    let mut attached_sessions: HashSet<String> = HashSet::new();
    // 嚴格以 targetId 去重（防止 setAutoAttach + 手動 attachToTarget 對同一遊戲 iframe 建出兩個 session 導致點 1 次變點 2 次！）
    let mut attached_targets: HashMap<String, String> = HashMap::new();
    let mut sid_to_tid: HashMap<String, String> = HashMap::new();
    let mut pending_attach_tids: HashSet<String> = HashSet::new();
    // 嚴格記錄實際已注入掛件欄的頂層遊戲主頁 session 集合（絕不被「🧰 工具」或「🖥️ 多開」彈窗覆寫導致主頁掛件欄 403！）
    let mut top_page_sessions: HashSet<String> = HashSet::new();
    let mut page_main_session: Option<String> = None;
    let mut sidebar_ctx_id: Option<i64> = None;
    let mut recent_touch_ts: VecDeque<u64> = VecDeque::with_capacity(12);
    let cache_sem = Arc::new(Semaphore::new(8));

    // 啟用全域 target 追蹤並自動附加新建立的 page / iframe
    let _ = send_cmd("Target.setDiscoverTargets", json!({"discover": true}), None);
    let init_targets_id = send_cmd("Target.getTargets", json!({}), None);

    let is_interesting_target = |tp: &str, u: &str| -> bool {
        let low = u.to_ascii_lowercase();
        if low.contains("doubleclick.net")
            || low.contains("googletagmanager")
            || low.contains("google-analytics")
            || low.starts_with("devtools://")
            || low.contains("/dock?")
        {
            return false;
        }
        // iframe 剛建立當下常是 about:blank 或空字串，必須立刻附加上去以免錯過遊戲載入！
        if tp == "iframe" {
            return true;
        }
        // 通用化：接受任意 http(s) 頂層頁；about:blank/空字串保留給剛建立、尚未導航的頁。
        tp == "page"
            && (low.is_empty()
                || low == "about:blank"
                || low.starts_with("http://")
                || low.starts_with("https://"))
    };

    let setup_session = |sid: &str, is_top: bool, attached: &mut HashSet<String>| {
        if !attached.insert(sid.to_string()) {
            return;
        }
        if is_top {
            let _ = send_cmd("Network.enable", json!({}), Some(sid));
            let _ = send_cmd(
                "Network.setBlockedURLs",
                json!({
                    "urls": [
                        "*://cm.g.doubleclick.net/partnerpixels*",
                        "*://www.googletagmanager.com/*",
                        "*://www.google-analytics.com/*"
                    ]
                }),
                Some(sid),
            );
        }
        if cfg.enable_cache && !cache_fetch_patterns().is_empty() {
            let _ = send_cmd("Fetch.enable", build_fetch_enable_params(), Some(sid));
        }
        if cfg.enable_zero_ext {
            for (m, p) in cdp_inject::build_injection_commands(
                cfg.idx,
                cfg.wan,
                &cfg.layout_mode,
                cfg.fps,
                is_top,
            ) {
                let _ = send_cmd(m, p, Some(sid));
            }
            // 對已經載入完成的頁面／遊戲 iframe 立即補跑一次主世界防休眠＋滑鼠轉觸控，打開當下 0 延遲可點！
            let _ = send_cmd(
                "Runtime.evaluate",
                json!({"expression": cdp_inject::build_keepalive_js(cfg.fps)}),
                Some(sid),
            );
        }
        let _ = send_cmd(
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
            Some(sid),
        );
    };

    while !stop.load(Ordering::SeqCst) {
        let frame = match timeout(Duration::from_secs(3), stream.next()).await {
            Ok(Some(Ok(f))) => f,
            Ok(Some(Err(_))) | Ok(None) => break,
            Err(_) => continue,
        };
        let txt = match frame {
            Message::Text(s) => s,
            Message::Close(_) => break,
            _ => continue,
        };
        // 零解析快路徑：僅掃描開頭前 160 bytes 丟棄高頻 Network.* / Page.* 雜訊事件，絕不誤吞嵌套字樣也不全掃大包！
        let head_end = txt
            .char_indices()
            .take_while(|(i, _)| *i < 160)
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(txt.len());
        let head = &txt[..head_end];
        if !head.contains("\"id\":")
            && (head.contains("\"method\":\"Network.") || head.contains("\"method\":\"Page."))
        {
            continue;
        }
        let v: Value = match serde_json::from_str(&txt) {
            Ok(x) => x,
            Err(_) => continue,
        };

        // 1. 處理指令回覆（例如 Target.getTargets、Fetch.getResponseBody）
        if let Some(id) = v.get("id").and_then(Value::as_u64) {
            if id == init_targets_id {
                if let Some(arr) = v.pointer("/result/targetInfos").and_then(Value::as_array) {
                    for t in arr {
                        let tp = t.get("type").and_then(Value::as_str).unwrap_or("");
                        let u = t.get("url").and_then(Value::as_str).unwrap_or("");
                        let tid = t.get("targetId").and_then(Value::as_str).unwrap_or("");
                        if !tid.is_empty()
                            && is_interesting_target(tp, u)
                            && !attached_targets.contains_key(tid)
                            && pending_attach_tids.insert(tid.to_string())
                        {
                            let _ = send_cmd(
                                "Target.attachToTarget",
                                json!({"targetId": tid, "flatten": true}),
                                None,
                            );
                        }
                    }
                }
            } else if let Some((sid, req_id, url, ct)) = pending_body.remove(&id) {
                if let Some(body_str) = v.pointer("/result/body").and_then(Value::as_str) {
                    let is_b64 = v
                        .pointer("/result/base64Encoded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let raw = if is_b64 {
                        base64::engine::general_purpose::STANDARD
                            .decode(body_str)
                            .unwrap_or_default()
                    } else {
                        body_str.as_bytes().to_vec()
                    };
                    if !raw.is_empty() {
                        let cache_bg = cache.clone();
                        tokio::spawn(async move {
                            let _ = cache_bg.put(&url, &ct, &raw).await;
                        });
                    }
                }
                let _ = send_cmd("Fetch.continueResponse", json!({"requestId": req_id}), Some(&sid));
            }
            continue;
        }

        let method = v.get("method").and_then(Value::as_str).unwrap_or("");
        let params = v.get("params").cloned().unwrap_or(json!({}));
        let ev_sid = v.get("sessionId").and_then(Value::as_str).unwrap_or("").to_string();

        match method {
            "Target.attachedToTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    let tp = params
                        .pointer("/targetInfo/type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let u = params
                        .pointer("/targetInfo/url")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tid = params
                        .pointer("/targetInfo/targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !tid.is_empty() {
                        pending_attach_tids.remove(tid);
                        if let Some(existing_sid) = attached_targets.get(tid) {
                            if existing_sid != sid {
                                // 同一 targetId 已有主 session，立即分離多餘重複 session（徹底根除連點兩次 / 重複滑動！）
                                let _ = send_cmd(
                                    "Target.detachFromTarget",
                                    json!({"sessionId": sid}),
                                    None,
                                );
                                continue;
                            }
                        }
                    }
                    let is_top = tp == "page";
                    if is_interesting_target(tp, u) {
                        // 僅在確定是遊戲頂層主頁（非 /dock? 或 127.0.0.1 多開彈窗）時加入權限白名單與更新 page_main_session！
                        if is_top {
                            top_page_sessions.insert(sid.to_string());
                            page_main_session = Some(sid.to_string());
                        }
                        if !tid.is_empty() {
                            attached_targets.insert(tid.to_string(), sid.to_string());
                            sid_to_tid.insert(sid.to_string(), tid.to_string());
                        }
                        setup_session(sid, is_top, &mut attached_sessions);
                    }
                }
            }
            "Runtime.executionContextCreated" if !ev_sid.is_empty() => {
                // 追蹤頂層隔離世界 __fufu_world 的 executionContextId，讓錄製即時 Toast 100% 彈出來！
                if top_page_sessions.contains(&ev_sid) {
                    if params.pointer("/context/name").and_then(Value::as_str)
                        == Some(cdp_inject::ISOLATED_WORLD)
                    {
                        if let Some(cid) = params.pointer("/context/id").and_then(Value::as_i64) {
                            sidebar_ctx_id = Some(cid);
                        }
                    }
                }
            }
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let tp = params
                    .pointer("/targetInfo/type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let u = params
                    .pointer("/targetInfo/url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tid = params
                    .pointer("/targetInfo/targetId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let attached_flag = params
                    .pointer("/targetInfo/attached")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !tid.is_empty()
                    && !attached_flag
                    && is_interesting_target(tp, u)
                    && !attached_targets.contains_key(tid)
                    && pending_attach_tids.insert(tid.to_string())
                {
                    let _ = send_cmd(
                        "Target.attachToTarget",
                        json!({"targetId": tid, "flatten": true}),
                        None,
                    );
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                    attached_sessions.remove(sid);
                    top_page_sessions.remove(sid);
                    // 清理該已分離 session 的懸空 pending_body，防止長掛記憶體洩漏
                    pending_body.retain(|_, v| v.0 != sid);
                    if page_main_session.as_deref() == Some(sid) {
                        page_main_session = top_page_sessions.iter().next().cloned();
                        sidebar_ctx_id = None;
                    }
                    if let Some(tid) = sid_to_tid.remove(sid) {
                        if attached_targets.get(&tid).map(|s| s.as_str()) == Some(sid) {
                            attached_targets.remove(&tid);
                            pending_attach_tids.remove(&tid);
                        }
                    }
                }
            }
            "Fetch.requestPaused" if cfg.enable_cache && !ev_sid.is_empty() => {
                let req_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let url = params
                    .pointer("/request/url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let http_method = params
                    .pointer("/request/method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET");
                // P0-6 修補：代理瞬斷時 responseErrorReason 存在但無 responseStatusCode，必須歸類為 Response 階段送 continueResponse！
                let has_err = params.get("responseErrorReason").is_some();
                let has_resp = params.get("responseStatusCode").is_some() || has_err;

                if has_err || http_method != "GET" || !AssetCache::is_cacheable_url(&url) {
                    if has_resp {
                        let _ = send_cmd("Fetch.continueResponse", json!({"requestId": req_id}), Some(&ev_sid));
                    } else {
                        let _ = send_cmd("Fetch.continueRequest", json!({"requestId": req_id}), Some(&ev_sid));
                    }
                    continue;
                }

                if !has_resp {
                    // Request 階段：以信號量限流非同步查本地共用快取，命中即 0 延遲直返且不爆瞬時 RAM！
                    let cache_c = cache.clone();
                    let tx_c = tx.clone();
                    let nid_c = next_id.clone();
                    let sid_c = ev_sid.clone();
                    let sem_c = cache_sem.clone();
                    tokio::spawn(async move {
                        let _permit = sem_c.acquire().await;
                        let cmd = if let Some((ct, body)) = cache_c.get(&url).await {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&body);
                            let id = nid_c.fetch_add(1, Ordering::Relaxed);
                            json!({
                                "id": id,
                                "sessionId": sid_c,
                                "method": "Fetch.fulfillRequest",
                                "params": {
                                    "requestId": req_id,
                                    "responseCode": 200,
                                    "responseHeaders": [
                                        {"name": "Content-Type", "value": ct},
                                        {"name": "Access-Control-Allow-Origin", "value": "*"},
                                        {"name": "Cache-Control", "value": "public, max-age=3600"}
                                    ],
                                    "body": b64
                                }
                            })
                        } else {
                            let id = nid_c.fetch_add(1, Ordering::Relaxed);
                            json!({
                                "id": id,
                                "sessionId": sid_c,
                                "method": "Fetch.continueRequest",
                                "params": {"requestId": req_id}
                            })
                        };
                        let _ = tx_c.send(cmd.to_string());
                    });
                } else {
                    // Response 階段：僅快取 HTTP 200 的靜態資源
                    let status = params
                        .get("responseStatusCode")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if status == 200 {
                        let mut ct = guess_content_type(&url).to_string();
                        if let Some(hdrs) = params.get("responseHeaders").and_then(Value::as_array) {
                            for h in hdrs {
                                if h.get("name")
                                    .and_then(Value::as_str)
                                    .map(|n| n.eq_ignore_ascii_case("content-type"))
                                    .unwrap_or(false)
                                {
                                    if let Some(val) = h.get("value").and_then(Value::as_str) {
                                        ct = val.to_string();
                                        break;
                                    }
                                }
                            }
                        }
                        let cid = send_cmd(
                            "Fetch.getResponseBody",
                            json!({"requestId": req_id}),
                            Some(&ev_sid),
                        );
                        pending_body.insert(cid, (ev_sid, req_id, url, ct));
                    } else {
                        let _ = send_cmd("Fetch.continueResponse", json!({"requestId": req_id}), Some(&ev_sid));
                    }
                }
            }
            "Runtime.bindingCalled" if cfg.enable_zero_ext && !ev_sid.is_empty() => {
                match cdp_inject::parse_binding_called(&params) {
                    Ok(BindingCall::Touch(tr)) => {
                        // 最後防線：近期 8 筆滑動視窗毫秒時間戳嚴格去重，物理保證絕不雙發！
                        if tr.ts > 0 {
                            if recent_touch_ts.contains(&tr.ts) {
                                continue;
                            }
                            if recent_touch_ts.len() >= 8 {
                                recent_touch_ts.pop_front();
                            }
                            recent_touch_ts.push_back(tr.ts);
                        }
                        let idx = cfg.idx;
                        let dur_ms = tr.dur_ms;
                        let path = tr.path;
                        let top_sid = page_main_session.clone();
                        let toast_ctx = sidebar_ctx_id;

                        // P1-4 修補：原生 .record 錄製在主事件迴圈內按順序直寫（微秒記憶體鎖），絕不並發 spawn 導致連點亂序！
                        if ldrec.is_live_recording(idx).await {
                            let kind_lbl = match tr.gesture {
                                TouchGesture::Tap { fx, fy } => {
                                    ldrec.push_live_tap(idx, fx, fy, dur_ms).await;
                                    "點擊"
                                }
                                TouchGesture::Swipe { fx1, fy1, fx2, fy2 } => {
                                    ldrec.push_live_swipe(idx, fx1, fy1, fx2, fy2, dur_ms, &path).await;
                                    "滑動"
                                }
                            };
                            let st_live = ldrec.live_rec_state(idx).await;
                            if let Some(ref sid) = top_sid {
                                let id = next_id.fetch_add(1, Ordering::Relaxed);
                                let js = cdp_inject::build_sidebar_toast_js(&format!(
                                    "🔴 錄製中：第 {} 步（{}）",
                                    st_live.actions_count, kind_lbl
                                ));
                                let mut eval_p = json!({"expression": js});
                                if let Some(cid) = toast_ctx {
                                    eval_p["contextId"] = json!(cid);
                                }
                                let _ = tx.send(
                                    json!({
                                        "id": id,
                                        "sessionId": sid,
                                        "method": "Runtime.evaluate",
                                        "params": eval_p
                                    })
                                    .to_string(),
                                );
                            }
                        }

                        let cdp_c = cdp.clone();
                        let rec_c = rec.clone();
                        let sync_c = sync_map.clone();
                        let tx_c = tx.clone();
                        let nid_c = next_id.clone();
                        tokio::spawn(async move {
                            let targets = sync_c.read().await.get(&idx).cloned().unwrap_or_default();
                            match tr.gesture {
                                TouchGesture::Tap { fx, fy } => {
                                    if !targets.is_empty() {
                                        for t in targets {
                                            let cc = cdp_c.clone();
                                            tokio::spawn(async move {
                                                let _ = cc.tap_game_ratio(19200 + t, fx, fy).await;
                                            });
                                        }
                                    }
                                    let r = rec_c
                                        .push_event(&cdp_c, idx, "tap".to_string(), fx, fy, 0.0, 0.0, 0.0, 0.0)
                                        .await;
                                    if r.get("recorded").and_then(Value::as_bool) == Some(true) {
                                        if let Some(sid) = top_sid {
                                            let cnt = r.get("count").and_then(Value::as_u64).unwrap_or(0);
                                            let lbl = r
                                                .pointer("/step/node_name")
                                                .and_then(Value::as_str)
                                                .filter(|s| !s.is_empty())
                                                .or_else(|| r.pointer("/step/node_text").and_then(Value::as_str).filter(|s| !s.is_empty()))
                                                .unwrap_or("座標");
                                            let id = nid_c.fetch_add(1, Ordering::Relaxed);
                                            let js = cdp_inject::build_sidebar_toast_js(&format!(
                                                "🔴 已錄第 {} 步：{}",
                                                cnt, lbl
                                            ));
                                            let mut eval_p = json!({"expression": js});
                                            if let Some(cid) = toast_ctx {
                                                eval_p["contextId"] = json!(cid);
                                            }
                                            let _ = tx_c.send(
                                                json!({
                                                    "id": id,
                                                    "sessionId": sid,
                                                    "method": "Runtime.evaluate",
                                                    "params": eval_p
                                                })
                                                .to_string(),
                                            );
                                        }
                                    }
                                }
                                TouchGesture::Swipe { fx1, fy1, fx2, fy2 } => {
                                    if !targets.is_empty() {
                                        for t in targets {
                                            let cc = cdp_c.clone();
                                            tokio::spawn(async move {
                                                let _ = cc.swipe_game_ratio(19200 + t, fx1, fy1, fx2, fy2).await;
                                            });
                                        }
                                    }
                                    let _ = rec_c
                                        .push_event(&cdp_c, idx, "swipe".to_string(), 0.0, 0.0, fx1, fy1, fx2, fy2)
                                        .await;
                                }
                            }
                        });
                    }
                    Ok(BindingCall::Api(req)) => {
                        // P0-8 嚴格權限封口：僅允許已注入掛件欄的頂層遊戲主頁呼叫，且帳密／狀態介面嚴禁跨台存取！
                        if !top_page_sessions.contains(&ev_sid)
                            || !is_api_scoped_to_idx(&req.path, req.body.as_ref(), cfg.idx)
                        {
                            let expr = cdp_inject::build_api_resolve_js(
                                req.id,
                                false,
                                &json!({"ok": false, "error": "forbidden"}),
                            );
                            let id = next_id.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.send(
                                json!({
                                    "id": id,
                                    "sessionId": ev_sid,
                                    "method": "Runtime.evaluate",
                                    "params": {"contextId": req.context_id, "expression": expr}
                                })
                                .to_string(),
                            );
                            continue;
                        }
                        // ROI #1 效能躍升：掛件欄每 1.5s 查 /api/dock/status/:idx 直接在記憶體內零 TCP、零 log clone 回應！
                        if req.path == format!("/api/dock/status/{}", cfg.idx) {
                            let scripts_c = scripts.clone();
                            let rec_c = rec.clone();
                            let ldrec_c = ldrec.clone();
                            let sync_c = sync_map.clone();
                            let mgr_c = mgr.clone();
                            let tx_c = tx.clone();
                            let nid_c = next_id.clone();
                            let sid_c = ev_sid.clone();
                            let idx = cfg.idx;
                            tokio::spawn(async move {
                                let bot_running = scripts_c.is_running(idx).await;
                                let (_, bot_paused, _) = scripts_c.state(idx).await;
                                let ld_playing = ldrec_c.status_map().await.contains_key(&idx);
                                let ld_paused = ldrec_c.is_paused(idx).await;
                                let live_st = ldrec_c.live_rec_state(idx).await;
                                let rec_st = rec_c.state(idx).await;
                                let ai_recording = rec_st.get("recording").and_then(Value::as_bool).unwrap_or(false);
                                let ai_count = rec_st.get("steps").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
                                let sync_count = sync_c.read().await.get(&idx).map(|v| v.len()).unwrap_or(0);
                                let (layout_mode, fps) = {
                                    let g = mgr_c.read().await;
                                    (
                                        g.settings.layout_mode.clone(),
                                        g.configs.get(&idx).map(|c| c.fps).unwrap_or(10),
                                    )
                                };
                                let data = json!({
                                    "bot_running": bot_running || ld_playing,
                                    "bot_paused": bot_paused,
                                    "ld_paused": ld_paused,
                                    "rec_recording": live_st.recording || ai_recording,
                                    "rec_count": if live_st.recording { live_st.actions_count } else { ai_count },
                                    "sync_count": sync_count,
                                    "layout_mode": layout_mode,
                                    "fps": fps
                                });
                                let expr = cdp_inject::build_api_resolve_js(req.id, true, &data);
                                let id = nid_c.fetch_add(1, Ordering::Relaxed);
                                let _ = tx_c.send(
                                    json!({
                                        "id": id,
                                        "sessionId": sid_c,
                                        "method": "Runtime.evaluate",
                                        "params": {"contextId": req.context_id, "expression": expr}
                                    })
                                    .to_string(),
                                );
                            });
                            continue;
                        }

                        let web_port = cfg.web_port;
                        let tx_c = tx.clone();
                        let nid_c = next_id.clone();
                        let sid_c = ev_sid.clone();
                        tokio::spawn(async move {
                            let (ok, data) = match call_local_api(
                                web_port,
                                &req.method,
                                &req.path,
                                req.body.as_ref(),
                            )
                            .await
                            {
                                Ok(v) => (true, v),
                                Err(e) => (false, json!({"ok": false, "error": e})),
                            };
                            let expr = cdp_inject::build_api_resolve_js(req.id, ok, &data);
                            let id = nid_c.fetch_add(1, Ordering::Relaxed);
                            let _ = tx_c.send(
                                json!({
                                    "id": id,
                                    "sessionId": sid_c,
                                    "method": "Runtime.evaluate",
                                    "params": {"contextId": req.context_id, "expression": expr}
                                })
                                .to_string(),
                            );
                        });
                    }
                    Err(_) => {}
                }
            }
            _ => {}
        }
    }

    writer.abort();
    stop.store(true, Ordering::SeqCst);
    sleep(Duration::from_millis(50)).await;
}
