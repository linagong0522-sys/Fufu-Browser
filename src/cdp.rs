use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout, Duration, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn http_get_local_json(port: u16, path: &str) -> Result<Value, String> {
    let mut stream = timeout(Duration::from_secs(3), TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| "CDP 連線逾時".to_string())?
        .map_err(|e| format!("CDP 無法連線: {}", e))?;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, port
    );
    stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;

    // Edge DevTools HTTP 會保持 Keep-Alive 不關連線，必須依 Content-Length 精準讀取，絕不能 read_to_end！
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;

    timeout(Duration::from_secs(3), async {
        loop {
            let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    header_end = Some(end);
                    let head = String::from_utf8_lossy(&raw[..pos]);
                    for line in head.lines() {
                        if let Some((k, v)) = line.split_once(':') {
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
    .map_err(|_| "讀取逾時".to_string())??;

    let body = match header_end {
        Some(he) => {
            let end = content_len.map(|cl| (he + cl).min(raw.len())).unwrap_or(raw.len());
            String::from_utf8_lossy(&raw[he..end]).to_string()
        }
        None => String::new(),
    };
    serde_json::from_str(&body).map_err(|e| format!("JSON 解析失敗: {}", e))
}

#[derive(Debug, Clone)]
pub struct ScreencastFrame {
    pub jpeg: Vec<u8>,
    pub game_ratio: f64,
    pub seq: u64,
}

#[derive(Debug, Clone)]
pub struct SavedWindowBounds {
    pub window_id: i64,
    pub left: i64,
    pub top: i64,
    pub width: i64,
    pub height: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthInfo {
    pub online: bool,
    pub title: String,
    pub url: String,
    pub hidden: bool,
    pub cc_frames: i64,
    pub target_fps: i64,
    pub fgui: bool,
    pub error: String,
}

struct CdpConn {
    ws: WsStream,
    next_id: u64,
    page_sid: String,
    iframe_sid: Option<String>,
    vp_w: f64,
    vp_h: f64,
    iframe_top: f64,
    sidebar_w: f64,
    vp_at: Instant,
    vp_dirty_until: Instant,
}

impl CdpConn {
    /// 只發送不等待 ACK（用於高頻滑動管線發送，杜絕每步往返延遲拖垮遊戲慣性速度！）
    async fn send_only(&mut self, method: &str, params: Value, sid: Option<&str>) -> Result<u64, String> {
        self.next_id += 1;
        let mid = self.next_id;
        let mut msg = json!({
            "id": mid,
            "method": method,
            "params": params
        });
        if let Some(s) = sid {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::Text(msg.to_string()))
            .await
            .map_err(|e| e.to_string())?;
        Ok(mid)
    }

    async fn call(&mut self, method: &str, params: Value, sid: Option<&str>) -> Result<Value, String> {
        self.next_id += 1;
        let mid = self.next_id;
        let mut msg = json!({
            "id": mid,
            "method": method,
            "params": params
        });
        if let Some(s) = sid {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::Text(msg.to_string()))
            .await
            .map_err(|e| e.to_string())?;

        timeout(Duration::from_secs(8), async {
            while let Some(frame) = self.ws.next().await {
                let frame = frame.map_err(|e| e.to_string())?;
                if let Message::Text(txt) = frame {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        if v.get("id").and_then(|x| x.as_u64()) == Some(mid) {
                            if let Some(err) = v.get("error") {
                                return Err(format!("{}: {}", method, err));
                            }
                            return Ok(v.get("result").cloned().unwrap_or(json!({})));
                        }
                    }
                }
            }
            Err("CDP WebSocket 已斷開".to_string())
        })
        .await
        .map_err(|_| format!("{} 逾時", method))?
    }

    /// 視窗若被「智慧排列」或手動拖拉改大小，每 1 秒自動即時重讀 innerWidth/innerHeight 與遊戲 iframe 實際 top 偏移，
    /// 徹底避免「舊視窗還沒重開沒長出頂部條卻誤用 1:1 座標」的錯位！
    async fn refresh_vp_if_stale(&mut self) {
        let now = Instant::now();
        if now >= self.vp_dirty_until && self.vp_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        let psid = self.page_sid.clone();
        let js = r#"(()=>{const f=document.querySelector('body > iframe');const t=f?f.getBoundingClientRect().top:0;const sb=document.getElementById('fufu-sidebar')||document.getElementById('fufu-dock-bar');const sw=sb?Math.round(sb.getBoundingClientRect().width||44):0;return [window.innerWidth,window.innerHeight,t,sw];})()"#;
        if let Ok(r) = self
            .call(
                "Runtime.evaluate",
                json!({"expression": js, "returnByValue": true}),
                Some(&psid),
            )
            .await
        {
            if let Some(arr) = r.pointer("/result/value").and_then(|v| v.as_array()) {
                if let (Some(w), Some(h)) = (
                    arr.first().and_then(|v| v.as_f64()),
                    arr.get(1).and_then(|v| v.as_f64()),
                ) {
                    if w > 80.0 && h > 80.0 {
                        self.vp_w = w;
                        self.vp_h = h;
                        self.iframe_top = arr.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
                        self.sidebar_w = arr.get(3).and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 80.0);
                        self.vp_at = Instant::now();
                    }
                }
            }
        }
    }

    async fn connect(port: u16, block_trackers: bool) -> Result<Self, String> {
        let ver = http_get_local_json(port, "/json/version").await?;
        let ws_url = ver
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "找不到 webSocketDebuggerUrl".to_string())?;
        let (ws, _) = timeout(Duration::from_secs(5), connect_async(ws_url))
            .await
            .map_err(|_| "WS 握手逾時".to_string())?
            .map_err(|e| format!("WS 連線失敗: {}", e))?;

        let mut conn = Self {
            ws,
            next_id: 0,
            page_sid: String::new(),
            iframe_sid: None,
            vp_w: 366.0,
            vp_h: 583.0,
            iframe_top: 0.0,
            sidebar_w: 0.0,
            vp_at: Instant::now() - Duration::from_secs(10),
            vp_dirty_until: Instant::now() - Duration::from_secs(1),
        };

        let targets = conn
            .call("Target.getTargets", json!({}), None)
            .await?
            .get("targetInfos")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        // 通用化：優先挑第一個真正載入 http(s) 的 page，其次才是 about:blank / 任意 page。
        let is_http_page = |t: &&Value| {
            t.get("type").and_then(|v| v.as_str()) == Some("page")
                && t.get("url")
                    .and_then(|v| v.as_str())
                    .map(|u| u.starts_with("http://") || u.starts_with("https://"))
                    .unwrap_or(false)
        };
        let page = targets
            .iter()
            .find(is_http_page)
            .or_else(|| {
                targets
                    .iter()
                    .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
            })
            .ok_or_else(|| "找不到 page target".to_string())?;

        let target_id = page
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "缺少 targetId".to_string())?;

        let att = conn
            .call(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
                None,
            )
            .await?;
        conn.page_sid = att
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let psid = conn.page_sid.clone();
        let _ = conn.call("Page.enable", json!({}), Some(&psid)).await;
        let _ = conn
            .call(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
                Some(&psid),
            )
            .await;

        // 精準攔截外殼頁 1x1 Google 歸因追蹤像素（每台省 ~41MB 子行程，絕不碰 目標頁面 與 CDN，紅包 100% 不受影響！）
        if block_trackers {
            let _ = conn.call("Network.enable", json!({}), Some(&psid)).await;
            let _ = conn
                .call(
                    "Network.setBlockedURLs",
                    json!({
                        "urls": [
                            "*://cm.g.doubleclick.net/partnerpixels*",
                            "*://www.googletagmanager.com/*",
                            "*://www.google-analytics.com/*"
                        ]
                    }),
                    Some(&psid),
                )
                .await;
        }

        // CDP 備援防斷線注入：若未來 Edge 更新意外禁用擴充，仍保證背景掛機永不休眠斷線
        let fallback_keepalive = r#"(()=>{if(window.__fufuCdpFallback)return;window.__fufuCdpFallback=true;try{Object.defineProperty(document,'hidden',{get:()=>false,configurable:true});Object.defineProperty(document,'visibilityState',{get:()=>'visible',configurable:true});}catch(e){}})();"#;
        let _ = conn
            .call(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": fallback_keepalive}),
                Some(&psid),
            )
            .await;

        if let Ok(r) = conn
            .call(
                "Runtime.evaluate",
                json!({"expression": "JSON.stringify([window.innerWidth,window.innerHeight])", "returnByValue": true}),
                Some(&psid),
            )
            .await
        {
            if let Some(s) = r.pointer("/result/value").and_then(|v| v.as_str()) {
                if let Ok(wh) = serde_json::from_str::<Vec<f64>>(s) {
                    if wh.len() == 2 && wh[0] > 50.0 && wh[1] > 50.0 {
                        conn.vp_w = wh[0];
                        conn.vp_h = wh[1];
                    }
                }
            }
        }

        // 嘗試掛載遊戲跨網域 iframe
        for t in &targets {
            if t.get("type").and_then(|v| v.as_str()) == Some("iframe") {
                let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if u.starts_with("http://") || u.starts_with("https://") {
                    if let Some(tid) = t.get("targetId").and_then(|v| v.as_str()) {
                        if let Ok(ia) = conn
                            .call(
                                "Target.attachToTarget",
                                json!({"targetId": tid, "flatten": true}),
                                None,
                            )
                            .await
                        {
                            conn.iframe_sid = ia
                                .get("sessionId")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            break;
                        }
                    }
                }
            }
        }

        Ok(conn)
    }

    /// 跨網域遊戲 iframe 延遲載入或重整後自動補 attach，確保背景降幀 (set_fps) 與語意重放永不失靈！
    async fn ensure_iframe_attached(&mut self) -> Option<String> {
        if let Some(ref s) = self.iframe_sid {
            return Some(s.clone());
        }
        if let Ok(tlist) = self.call("Target.getTargets", json!({}), None).await {
            if let Some(arr) = tlist.get("targetInfos").and_then(|v| v.as_array()) {
                for t in arr {
                    if t.get("type").and_then(|v| v.as_str()) == Some("iframe") {
                        let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        if u.starts_with("http://") || u.starts_with("https://") {
                            if let Some(tid) = t.get("targetId").and_then(|v| v.as_str()) {
                                if let Ok(ia) = self
                                    .call(
                                        "Target.attachToTarget",
                                        json!({"targetId": tid, "flatten": true}),
                                        None,
                                    )
                                    .await
                                {
                                    if let Some(sid) = ia.get("sessionId").and_then(|v| v.as_str()) {
                                        self.iframe_sid = Some(sid.to_string());
                                        return self.iframe_sid.clone();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

pub struct CdpPool {
    sessions: Mutex<HashMap<u16, Arc<Mutex<Option<CdpConn>>>>>,
    block_trackers: Arc<AtomicBool>,
    /// 統一管理跨 Hub（H.264 ＋ Screencast）的原始桌面視窗座標，杜絕降級／切流時互踩覆寫原尺寸！
    hd_bounds: Mutex<HashMap<u16, SavedWindowBounds>>,
}

impl CdpPool {
    pub fn new(block_trackers: bool) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            block_trackers: Arc::new(AtomicBool::new(block_trackers)),
            hd_bounds: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_block_trackers(&self, enabled: bool) {
        self.block_trackers.store(enabled, Ordering::SeqCst);
    }

    async fn connect_port(&self, port: u16) -> Result<CdpConn, String> {
        CdpConn::connect(port, self.block_trackers.load(Ordering::SeqCst)).await
    }

    async fn get_slot(&self, port: u16) -> Arc<Mutex<Option<CdpConn>>> {
        let mut map = self.sessions.lock().await;
        map.entry(port)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone()
    }

    pub async fn drop_port(&self, port: u16) {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        *guard = None;
    }

    /// 零閃爍擷取畫面 JPEG ＋ 回傳純遊戲區寬度占比（絕不傳 CDP `clip` 參數，徹底根除 Chromium 158 每次截圖重算視口導致右側 44px 邊框狂閃甚至卡死的 Bug！）
    pub async fn screenshot_jpeg_meta(&self, port: u16, quality: u8) -> Result<(Vec<u8>, f64), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            let vp_w = conn.vp_w.max(100.0);
            let game_w = (vp_w - conn.sidebar_w).max(100.0);
            let game_ratio = (game_w / vp_w).clamp(0.5, 1.0);
            match conn
                .call(
                    "Page.captureScreenshot",
                    json!({
                        "format": "jpeg",
                        "quality": quality,
                        "fromSurface": true
                    }),
                    Some(&psid),
                )
                .await
            {
                Ok(res) => {
                    let b64 = res
                        .get("data")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| "無截圖資料".to_string())?;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| e.to_string())?;
                    return Ok((bytes, game_ratio));
                }
                Err(e) => {
                    *guard = None;
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        Err("screenshot failed".to_string())
    }

    pub async fn screenshot_jpeg(&self, port: u16, quality: u8) -> Result<Vec<u8>, String> {
        self.screenshot_jpeg_meta(port, quality)
            .await
            .map(|(bytes, _)| bytes)
    }

    /// 將雷電 Chrome 遊戲區比例 (360x560) 透過 Cocos SHOW_ALL (750x1334) 等比置中換算為目前任意尺寸芙芙視窗的精準像素座標，
    /// 徹底消除「雷電較寬 (rootW=857.6) vs 芙芙較瘦 (rootW=780.8)」造成的左右寬度偏移！
    fn map_ld_ratio_to_fufu_px(fx_ld: f64, fy_ld: f64, game_w: f64, vp_h: f64) -> (f64, f64) {
        const DESIGN_W: f64 = 750.0;
        const DESIGN_H: f64 = 1334.0;
        const LD_W: f64 = 360.0;
        const LD_H: f64 = 560.0;

        let s_ld = (LD_W / DESIGN_W).min(LD_H / DESIGN_H);
        let ox_ld = (LD_W - DESIGN_W * s_ld) * 0.5;
        let oy_ld = (LD_H - DESIGN_H * s_ld) * 0.5;
        let gx = (fx_ld * LD_W - ox_ld) / s_ld;
        let gy = (fy_ld * LD_H - oy_ld) / s_ld;

        let s_ff = (game_w / DESIGN_W).min(vp_h / DESIGN_H);
        let ox_ff = (game_w - DESIGN_W * s_ff) * 0.5;
        let oy_ff = (vp_h - DESIGN_H * s_ff) * 0.5;
        let x = ((ox_ff + gx * s_ff).clamp(1.0, (game_w - 3.0).max(1.0)) * 10.0).round() / 10.0;
        let y = ((oy_ff + gy * s_ff).clamp(1.0, (vp_h - 2.0).max(1.0)) * 10.0).round() / 10.0;
        (x, y)
    }

    /// 在頁面上短暫閃出一個半透明紅圈準星（0.65 秒後自動消失，pointer-events:none 絕不干擾遊戲），方便肉眼確認雷電錄製落點！
    async fn flash_debug_dot(conn: &mut CdpConn, psid: &str, x: f64, y: f64, is_swipe: bool) {
        let color = if is_swipe { "#38bdf8" } else { "#ff2d55" };
        let js = format!(
            "(()=>{{const d=document.createElement('div');d.style.cssText='position:fixed;left:{x:.1}px;top:{y:.1}px;width:14px;height:14px;margin:-7px 0 0 -7px;border:2px solid {c};background:rgba(255,45,85,.35);border-radius:50%;pointer-events:none;z-index:2147483646;transition:opacity .5s;';document.documentElement.appendChild(d);setTimeout(()=>d.style.opacity='0',250);setTimeout(()=>d.remove(),760);}})()",
            x = x,
            y = y,
            c = color
        );
        let _ = conn
            .call("Runtime.evaluate", json!({"expression": js}), Some(psid))
            .await;
    }

    pub async fn tap_ld_ex(
        &self,
        port: u16,
        fx_ld: f64,
        fy_ld: f64,
        hold_ms: u64,
        aspect_fit: bool,
        show_dot: bool,
    ) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            // 若目標視窗已經長出 12.5% 雷電頂條 (iframe_top >= 8px) 且 !aspect_fit：1:1 原生復刻直投
            // 若為滿版模式 (iframe_top < 8px) 且 !aspect_fit：ldrecord 已依設定算好比例，直投遊戲區不重複扣 12.5%
            // 若 aspect_fit == true：以 Cocos SHOW_ALL 等比置中換算
            let (x, y) = if !aspect_fit {
                let x = ((fx_ld * game_w).clamp(1.0, (game_w - 3.0).max(1.0)) * 10.0).round() / 10.0;
                let y = ((fy_ld * conn.vp_h).clamp(1.0, (conn.vp_h - 2.0).max(1.0)) * 10.0).round() / 10.0;
                (x, y)
            } else {
                Self::map_ld_ratio_to_fufu_px(fx_ld, fy_ld, game_w, conn.vp_h)
            };
            if show_dot {
                Self::flash_debug_dot(conn, &psid, x, y, false).await;
            }
            let pt = json!([{"x": x, "y": y, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]);
            let r1 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchStart", "touchPoints": pt}),
                    Some(&psid),
                )
                .await;
            sleep(Duration::from_millis(hold_ms.clamp(25, 1500))).await;
            let r2 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchEnd", "touchPoints": []}),
                    Some(&psid),
                )
                .await;
            if r1.is_ok() && r2.is_ok() {
                return Ok(());
            }
            *guard = None;
            if attempt == 1 {
                return Err("tap_ld failed".to_string());
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn swipe_ld_ex(
        &self,
        port: u16,
        fx1: f64,
        fy1: f64,
        fx2: f64,
        fy2: f64,
        hold_ms: u64,
        aspect_fit: bool,
        show_dot: bool,
    ) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            let map_pt = |fx: f64, fy: f64| -> (f64, f64) {
                if !aspect_fit {
                    (
                        (fx * game_w).clamp(1.0, (game_w - 3.0).max(1.0)),
                        (fy * conn.vp_h).clamp(1.0, (conn.vp_h - 2.0).max(1.0)),
                    )
                } else {
                    Self::map_ld_ratio_to_fufu_px(fx, fy, game_w, conn.vp_h)
                }
            };
            let (x1, y1) = map_pt(fx1, fy1);
            let (x2, y2) = map_pt(fx2, fy2);
            if show_dot {
                Self::flash_debug_dot(conn, &psid, x1, y1, true).await;
            }
            let r1 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchStart", "touchPoints": [{"x": x1, "y": y1, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                    Some(&psid),
                )
                .await;
            if r1.is_err() {
                *guard = None;
                if attempt == 1 {
                    return Err("swipe_ld failed".to_string());
                }
                continue;
            }
            let steps = 10usize;
            let step_ms = (hold_ms.clamp(120, 1600) / steps as u64).max(12);
            for step in 1..=steps {
                let r = step as f64 / steps as f64;
                let xi = x1 + (x2 - x1) * r;
                let yi = y1 + (y2 - y1) * r;
                let _ = conn
                    .call(
                        "Input.dispatchTouchEvent",
                        json!({"type": "touchMove", "touchPoints": [{"x": xi, "y": yi, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                        Some(&psid),
                    )
                    .await;
                sleep(Duration::from_millis(step_ms)).await;
            }
            let r2 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchEnd", "touchPoints": []}),
                    Some(&psid),
                )
                .await;
            if r2.is_ok() {
                return Ok(());
            }
            *guard = None;
            if attempt == 1 {
                return Err("swipe_ld end failed".to_string());
            }
        }
        Ok(())
    }

    /// 雷電座標換算（不截斷視窗外超界拖動，供 touchMove 原樣還原滑鼠拖出視窗外的超長滑動）
    fn map_ld_ratio_unclamped(fx_ld: f64, fy_ld: f64, game_w: f64, vp_h: f64) -> (f64, f64) {
        const DESIGN_W: f64 = 750.0;
        const DESIGN_H: f64 = 1334.0;
        const LD_W: f64 = 360.0;
        const LD_H: f64 = 560.0;

        let s_ld = (LD_W / DESIGN_W).min(LD_H / DESIGN_H);
        let ox_ld = (LD_W - DESIGN_W * s_ld) * 0.5;
        let oy_ld = (LD_H - DESIGN_H * s_ld) * 0.5;
        let gx = (fx_ld * LD_W - ox_ld) / s_ld;
        let gy = (fy_ld * LD_H - oy_ld) / s_ld;

        let s_ff = (game_w / DESIGN_W).min(vp_h / DESIGN_H);
        let ox_ff = (game_w - DESIGN_W * s_ff) * 0.5;
        let oy_ff = (vp_h - DESIGN_H * s_ff) * 0.5;
        let x = ((ox_ff + gx * s_ff) * 10.0).round() / 10.0;
        let y = ((oy_ff + gy * s_ff) * 10.0).round() / 10.0;
        (x, y)
    }

    /// 雷電 .record 原生全軌跡 1:1 物理重放（採用 CDP 零延遲管線發送，完整還原視窗外超界拖動、高速甩滑慣性與長停煞車！）
    /// `points`: `[(dt_ms_from_start, fx, fy), ...]`；`end_dt_ms`: touchEnd 相對於 touchStart 的真實毫秒數
    pub async fn play_ld_gesture(
        &self,
        port: u16,
        points: &[(u64, f64, f64)],
        end_dt_ms: u64,
        speed: f64,
        swipe_scale: f64,
        aspect_fit: bool,
        show_dot: bool,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        if points.is_empty() {
            return Ok(());
        }
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        conn.refresh_vp_if_stale().await;
        let psid = conn.page_sid.clone();
        let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
        let vp_h = conn.vp_h;

        // 起點必須夾在遊戲區內確保捕獲遊戲 iframe 且不誤觸右邊框；移動點絕不 clamp，完整還原拖出視窗外的超長滑動！
        let map_start = |fx: f64, fy: f64| -> (f64, f64) {
            if !aspect_fit {
                (
                    ((fx * game_w).clamp(1.0, (game_w - 3.0).max(1.0)) * 10.0).round() / 10.0,
                    ((fy * vp_h).clamp(1.0, (vp_h - 2.0).max(1.0)) * 10.0).round() / 10.0,
                )
            } else {
                Self::map_ld_ratio_to_fufu_px(fx, fy, game_w, vp_h)
            }
        };
        let map_move = |fx: f64, fy: f64| -> (f64, f64) {
            if !aspect_fit {
                (
                    ((fx * game_w) * 10.0).round() / 10.0,
                    ((fy * vp_h) * 10.0).round() / 10.0,
                )
            } else {
                Self::map_ld_ratio_unclamped(fx, fy, game_w, vp_h)
            }
        };

        let speed = speed.clamp(0.5, 8.0);
        let scale = swipe_scale.clamp(0.5, 2.5);
        let (_, fx0, fy0) = points[0];
        let (x0, y0) = map_start(fx0, fy0);
        if show_dot {
            Self::flash_debug_dot(conn, &psid, x0, y0, points.len() > 1).await;
        }

        let start = Instant::now();
        // 使用 send_only 管線直送 touchStart 與全部 touchMove（0ms ACK 阻塞，讓遊戲 ScrollPane 收到 100% 真實甩滑速度！）
        if let Err(e) = conn
            .send_only(
                "Input.dispatchTouchEvent",
                json!({"type": "touchStart", "touchPoints": [{"x": x0, "y": y0, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                Some(&psid),
            )
            .await
        {
            *guard = None;
            return Err(e);
        }

        let mut last_x = x0;
        let mut last_y = y0;
        let mut last_move_dt = 0u64;

        for &(dt_ms, fx, fy) in points.iter().skip(1) {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            let target_ms = ((dt_ms as f64) / speed).round() as u64;
            loop {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                let el = start.elapsed().as_millis() as u64;
                if el >= target_ms {
                    break;
                }
                sleep(Duration::from_millis((target_ms - el).min(15))).await;
            }
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            // 以起點為錨點套用滑動距離倍率，並完整保留視窗外超界座標（絕不 clamp(0,1)！）
            let sfx = (fx0 + (fx - fx0) * scale).clamp(-5.0, 6.0);
            let sfy = (fy0 + (fy - fy0) * scale).clamp(-5.0, 6.0);
            let (xi, yi) = map_move(sfx, sfy);
            if let Err(e) = conn
                .send_only(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchMove", "touchPoints": [{"x": xi, "y": yi, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                    Some(&psid),
                )
                .await
            {
                *guard = None;
                return Err(e);
            }
            last_x = xi;
            last_y = yi;
            last_move_dt = dt_ms;
        }

        // 僅在明確長停煞車（>= 220ms）時才在放手前補 0 位移 touchMove 清慣性；短間隔快速甩滑完整保留慣性！
        let end_target_ms = ((end_dt_ms as f64) / speed).round() as u64;
        let brake_ms = end_dt_ms.saturating_sub(last_move_dt);
        if !cancel.load(Ordering::SeqCst) && brake_ms >= 220 {
            let pre_end_ms = end_target_ms.saturating_sub(25);
            while !cancel.load(Ordering::SeqCst) {
                let el = start.elapsed().as_millis() as u64;
                if el >= pre_end_ms {
                    break;
                }
                sleep(Duration::from_millis((pre_end_ms - el).min(20))).await;
            }
            if !cancel.load(Ordering::SeqCst) {
                let _ = conn
                    .send_only(
                        "Input.dispatchTouchEvent",
                        json!({"type": "touchMove", "touchPoints": [{"x": last_x, "y": last_y, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                        Some(&psid),
                    )
                    .await;
            }
        }

        while !cancel.load(Ordering::SeqCst) {
            let el = start.elapsed().as_millis() as u64;
            if el >= end_target_ms {
                break;
            }
            sleep(Duration::from_millis((end_target_ms - el).min(15))).await;
        }

        // 最後 touchEnd 使用 conn.call 等待確認，同時自動排空前面所有管線 ACK，不污染後續指令
        let r_end = conn
            .call(
                "Input.dispatchTouchEvent",
                json!({"type": "touchEnd", "touchPoints": []}),
                Some(&psid),
            )
            .await;
        if r_end.is_err() {
            *guard = None;
            return Err("play_ld_gesture end failed".to_string());
        }
        Ok(())
    }

    /// 統一遊戲 iframe 比例點擊（自動扣除頂部 iframe_top 偏移，在 ld_1to1 與 full 雙模式下皆 0 誤差！）
    pub async fn tap_game_ratio(&self, port: u16, fx: f64, fy: f64) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            let top = conn.iframe_top.clamp(0.0, conn.vp_h * 0.4);
            let game_h = (conn.vp_h - top).max(100.0);
            let x = ((fx * game_w).clamp(1.0, (game_w - 3.0).max(1.0)) * 10.0).round() / 10.0;
            let y = (((top + fy * game_h).clamp(top + 1.0, (conn.vp_h - 2.0).max(top + 1.0))) * 10.0)
                .round()
                / 10.0;
            let pt = json!([{"x": x, "y": y, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]);
            let r1 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchStart", "touchPoints": pt}),
                    Some(&psid),
                )
                .await;
            sleep(Duration::from_millis(60)).await;
            let r2 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchEnd", "touchPoints": []}),
                    Some(&psid),
                )
                .await;
            if r1.is_ok() && r2.is_ok() {
                return Ok(());
            }
            *guard = None;
            if attempt == 1 {
                return Err("tap_game_ratio failed".to_string());
            }
        }
        Ok(())
    }

    /// 統一遊戲 iframe 比例滑動（自動扣除頂部 iframe_top 偏移，雙模式 0 誤差！）
    pub async fn swipe_game_ratio(
        &self,
        port: u16,
        fx1: f64,
        fy1: f64,
        fx2: f64,
        fy2: f64,
    ) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            let top = conn.iframe_top.clamp(0.0, conn.vp_h * 0.4);
            let game_h = (conn.vp_h - top).max(100.0);
            let max_x = (game_w - 3.0).max(1.0);
            let max_y = (conn.vp_h - 2.0).max(top + 1.0);
            let (x1, y1) = (
                (fx1 * game_w).clamp(1.0, max_x),
                (top + fy1 * game_h).clamp(top + 1.0, max_y),
            );
            let (x2, y2) = (
                (fx2 * game_w).clamp(1.0, max_x),
                (top + fy2 * game_h).clamp(top + 1.0, max_y),
            );
            let r1 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchStart", "touchPoints": [{"x": x1, "y": y1, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                    Some(&psid),
                )
                .await;
            if r1.is_err() {
                *guard = None;
                if attempt == 1 {
                    return Err("swipe_game_ratio failed".to_string());
                }
                continue;
            }
            // 緩出減速曲線 (Ease-Out) + 終點靜止煞車：避免從機高速甩放觸發 Cocos/FairyGUI 慣性飄移！
            const STEPS: usize = 12;
            for step in 1..=STEPS {
                let t = step as f64 / STEPS as f64;
                let r = 1.0 - (1.0 - t) * (1.0 - t);
                let xi = x1 + (x2 - x1) * r;
                let yi = y1 + (y2 - y1) * r;
                let _ = conn
                    .call(
                        "Input.dispatchTouchEvent",
                        json!({"type": "touchMove", "touchPoints": [{"x": xi, "y": yi, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                        Some(&psid),
                    )
                    .await;
                sleep(Duration::from_millis(18)).await;
            }
            // 終點煞車定格 ~105ms（讓遊戲引擎末速度追蹤歸零，穩穩停在跟主控相同的位置不亂飄！）
            sleep(Duration::from_millis(50)).await;
            let _ = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchMove", "touchPoints": [{"x": x2, "y": y2, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                    Some(&psid),
                )
                .await;
            sleep(Duration::from_millis(55)).await;
            let r2 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchEnd", "touchPoints": []}),
                    Some(&psid),
                )
                .await;
            if r2.is_ok() {
                return Ok(());
            }
            *guard = None;
            if attempt == 1 {
                return Err("swipe_game_ratio end failed".to_string());
            }
        }
        Ok(())
    }

    pub async fn tap_ratio(&self, port: u16, fx: f64, fy: f64) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            // 扣除右側 44px 雷電邊框欄，並嚴格夾在遊戲區內緣 -3px 與 radius=1，物理杜絕誤觸右邊框按鈕！
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            let x = ((fx * game_w).clamp(1.0, (game_w - 3.0).max(1.0)) * 10.0).round() / 10.0;
            let y = ((fy * conn.vp_h).clamp(1.0, (conn.vp_h - 2.0).max(1.0)) * 10.0).round() / 10.0;
            let pt = json!([{"x": x, "y": y, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]);
            let r1 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchStart", "touchPoints": pt}),
                    Some(&psid),
                )
                .await;
            sleep(Duration::from_millis(60)).await;
            let r2 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchEnd", "touchPoints": []}),
                    Some(&psid),
                )
                .await;
            if r1.is_ok() && r2.is_ok() {
                return Ok(());
            }
            *guard = None;
            if attempt == 1 {
                return Err("tap failed".to_string());
            }
        }
        Ok(())
    }

    pub async fn swipe_ratio(
        &self,
        port: u16,
        fx1: f64,
        fy1: f64,
        fx2: f64,
        fy2: f64,
    ) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.connect_port(port).await?);
            }
            let conn = guard.as_mut().unwrap();
            conn.refresh_vp_if_stale().await;
            let psid = conn.page_sid.clone();
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            let max_x = (game_w - 3.0).max(1.0);
            let max_y = (conn.vp_h - 2.0).max(1.0);
            let (x1, y1) = ((fx1 * game_w).clamp(1.0, max_x), (fy1 * conn.vp_h).clamp(1.0, max_y));
            let (x2, y2) = ((fx2 * game_w).clamp(1.0, max_x), (fy2 * conn.vp_h).clamp(1.0, max_y));
            let r1 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchStart", "touchPoints": [{"x": x1, "y": y1, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                    Some(&psid),
                )
                .await;
            if r1.is_err() {
                *guard = None;
                if attempt == 1 {
                    return Err("swipe failed".to_string());
                }
                continue;
            }
            // 緩出減速曲線 (Ease-Out) + 終點靜止煞車：避免從機高速甩放觸發 Cocos/FairyGUI 慣性飄移！
            const STEPS: usize = 12;
            for step in 1..=STEPS {
                let t = step as f64 / STEPS as f64;
                let r = 1.0 - (1.0 - t) * (1.0 - t);
                let xi = x1 + (x2 - x1) * r;
                let yi = y1 + (y2 - y1) * r;
                let _ = conn
                    .call(
                        "Input.dispatchTouchEvent",
                        json!({"type": "touchMove", "touchPoints": [{"x": xi, "y": yi, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                        Some(&psid),
                    )
                    .await;
                sleep(Duration::from_millis(18)).await;
            }
            // 終點煞車定格 ~105ms（讓遊戲引擎末速度追蹤歸零，穩穩停在跟主控相同的位置不亂飄！）
            sleep(Duration::from_millis(50)).await;
            let _ = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchMove", "touchPoints": [{"x": x2, "y": y2, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]}),
                    Some(&psid),
                )
                .await;
            sleep(Duration::from_millis(55)).await;
            let r2 = conn
                .call(
                    "Input.dispatchTouchEvent",
                    json!({"type": "touchEnd", "touchPoints": []}),
                    Some(&psid),
                )
                .await;
            if r2.is_ok() {
                return Ok(());
            }
            *guard = None;
            if attempt == 1 {
                return Err("swipe end failed".to_string());
            }
        }
        Ok(())
    }

    /// 錄製專用：根據點擊比例 (fx, fy)，毫秒級找出當下命中的最精準可見 FairyGUI 節點名/文字/路徑與頂層彈窗。
    pub async fn hit_test_fgui(&self, port: u16, fx: f64, fy: f64) -> Value {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            if let Ok(c) = self.connect_port(port).await {
                *guard = Some(c);
            } else {
                return json!({});
            }
        }
        let conn = guard.as_mut().unwrap();
        if conn.iframe_sid.is_none() {
            match conn.call("Target.getTargets", json!({}), None).await {
                Ok(tlist) => {
                    if let Some(arr) = tlist.get("targetInfos").and_then(|v| v.as_array()) {
                        for t in arr {
                            if t.get("type").and_then(|v| v.as_str()) == Some("iframe") {
                                let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                                if u.starts_with("http://") || u.starts_with("https://") {
                                    if let Some(tid) = t.get("targetId").and_then(|v| v.as_str()) {
                                        if let Ok(ia) = conn
                                            .call("Target.attachToTarget", json!({"targetId": tid, "flatten": true}), None)
                                            .await
                                        {
                                            conn.iframe_sid = ia.get("sessionId").and_then(|v| v.as_str()).map(|s| s.to_string());
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    *guard = None;
                    return json!({});
                }
            }
        }
        let isid = match conn.iframe_sid.clone() {
            Some(s) => s,
            None => return json!({}),
        };

        let js = format!(
            r#"(function(){{
              var w = window;
              try {{ if (typeof fgui === 'undefined' && w.frames && w.frames[0] && w.frames[0].fgui) w = w.frames[0]; }} catch(e){{}}
              if (!w.fgui || !w.fgui.GRoot || !w.fgui.GRoot.inst) return '{{}}';
              var root = w.fgui.GRoot.inst;
              var gx = {0} * root.width;
              var gy = {1} * root.height;
              var best = null;
              var bestScore = 1e18;
              var topPopup = '';
              function walk(obj, path) {{
                if (!obj || obj.visible === false || obj.alpha === 0) return;
                var nm = obj.name || '';
                var curPath = path ? (path + '/' + nm) : nm;
                if (curPath.indexOf('popupLayer/') >= 0) {{
                  var seg = curPath.split('popupLayer/')[1].split('/')[0];
                  if (seg) topPopup = seg;
                }}
                try {{
                  var pt = obj.localToGlobal(0, 0);
                  var ow = obj.width || 0, oh = obj.height || 0;
                  if (ow > 8 && oh > 8 && ow < root.width * 0.95 && oh < root.height * 0.95) {{
                    if (gx >= pt.x - 10 && gx <= pt.x + ow + 10 && gy >= pt.y - 10 && gy <= pt.y + oh + 10) {{
                      var area = ow * oh;
                      var isBtn = (nm.indexOf('btn') === 0 || nm.indexOf('Btn') >= 0 || obj.constructor && obj.constructor.name === 'GButton');
                      var score = isBtn ? area * 0.25 : area;
                      if (score < bestScore && nm && nm !== 'n0' && nm !== 'bg') {{
                        bestScore = score;
                        var txt = '';
                        try {{ txt = (obj.text || obj.title || '').replace(/\[\/?color[^\]]*\]/g, '').trim(); }} catch(e){{}}
                        if (!txt && obj._children) {{
                          for (var k = 0; k < obj._children.length; k++) {{
                            var ch = obj._children[k];
                            var ct = (ch && (ch.text || ch.title) || '').replace(/\[\/?color[^\]]*\]/g, '').trim();
                            if (ct) {{ txt = ct; break; }}
                          }}
                        }}
                        best = {{ node_name: nm, node_text: txt.slice(0, 24), node_path: curPath, top_popup: topPopup }};
                      }}
                    }}
                  }}
                }} catch(e){{}}
                if (obj._children) {{
                  for (var i = 0; i < obj._children.length; i++) walk(obj._children[i], curPath);
                }}
              }}
              walk(root, '');
              if (!best) best = {{ node_name: '', node_text: '', node_path: '', top_popup: topPopup }};
              else best.top_popup = topPopup;
              return JSON.stringify(best);
            }})()"#,
            fx, fy
        );
        match conn
            .call("Runtime.evaluate", json!({"expression": js, "returnByValue": true}), Some(&isid))
            .await
        {
            Ok(r) => {
                if let Some(s) = r.pointer("/result/value").and_then(|v| v.as_str()) {
                    if let Ok(v) = serde_json::from_str::<Value>(s) {
                        return v;
                    }
                }
            }
            Err(_) => {
                conn.iframe_sid = None;
            }
        }
        json!({})
    }

    /// 智慧重放專用：依節點名或文字尋找即時比例座標 (fx, fy)。
    pub async fn find_node_ratio(&self, port: u16, node_name: &str, node_text: &str) -> Option<(f64, f64)> {
        if node_name.is_empty() && node_text.is_empty() {
            return None;
        }
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = self.connect_port(port).await.ok();
        }
        let conn = guard.as_mut()?;
        let isid = conn.ensure_iframe_attached().await?;
        let nn = serde_json::to_string(node_name).unwrap_or_else(|_| "\"\"".to_string());
        let nt = serde_json::to_string(node_text).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!(
            r#"(function(){{
              var w = window;
              try {{ if (typeof fgui === 'undefined' && w.frames && w.frames[0] && w.frames[0].fgui) w = w.frames[0]; }} catch(e){{}}
              if (!w.fgui || !w.fgui.GRoot || !w.fgui.GRoot.inst) return '';
              var root = w.fgui.GRoot.inst;
              var wantN = {0}, wantT = {1};
              var hitN = null, hitT = null;
              function walk(obj) {{
                if (!obj || obj.visible === false || obj.alpha === 0) return;
                var nm = obj.name || '';
                var txt = '';
                try {{ txt = (obj.text || obj.title || '').replace(/\[\/?color[^\]]*\]/g, '').trim(); }} catch(e){{}}
                if (wantN && nm === wantN && !hitN) hitN = obj;
                if (wantT && txt === wantT && !hitT) hitT = obj;
                if (obj._children) for (var i = 0; i < obj._children.length; i++) walk(obj._children[i]);
              }}
              walk(root);
              var target = hitN || hitT;
              if (!target) return '';
              var pt = target.localToGlobal(0, 0);
              var cx = (pt.x + (target.width || 0) * 0.5) / root.width;
              var cy = (pt.y + (target.height || 0) * 0.5) / root.height;
              if (cx < 0 || cx > 1 || cy < 0 || cy > 1) return '';
              return JSON.stringify([cx, cy]);
            }})()"#,
            nn, nt
        );
        let r = match conn
            .call("Runtime.evaluate", json!({"expression": js, "returnByValue": true}), Some(&isid))
            .await
        {
            Ok(v) => v,
            Err(_) => {
                conn.iframe_sid = None;
                return None;
            }
        };
        let s = r.pointer("/result/value").and_then(|v| v.as_str())?;
        let arr = serde_json::from_str::<Vec<f64>>(s).ok()?;
        if arr.len() == 2 {
            Some((arr[0], arr[1]))
        } else {
            None
        }
    }

    pub async fn send_text(&self, port: u16, text: &str) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        let escaped = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!(
            r#"(() => {{
              const el = document.activeElement;
              if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) {{
                const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                const next = (el.value || '') + {};
                if (desc && desc.set) desc.set.call(el, next); else el.value = next;
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                return 'dom';
              }}
              return 'cdp';
            }})()"#,
            escaped
        );
        let r = match conn
            .call(
                "Runtime.evaluate",
                json!({"expression": js, "returnByValue": true}),
                Some(&psid),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                *guard = None;
                return Err(e);
            }
        };
        if r.pointer("/result/value").and_then(|v| v.as_str()) != Some("dom") {
            if let Err(e) = conn
                .call("Input.insertText", json!({"text": text}), Some(&psid))
                .await
            {
                *guard = None;
                return Err(e);
            }
        }
        Ok(())
    }

    pub async fn send_key(&self, port: u16, key: &str) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        if key == "Backspace" {
            let js = r#"(() => {
              const el = document.activeElement;
              if (el && (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA')) {
                const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                const next = (el.value || '').slice(0, -1);
                if (desc && desc.set) desc.set.call(el, next); else el.value = next;
                el.dispatchEvent(new Event('input', { bubbles: true }));
                return 'dom';
              }
              return 'cdp';
            })()"#;
            if let Ok(r) = conn
                .call(
                    "Runtime.evaluate",
                    json!({"expression": js, "returnByValue": true}),
                    Some(&psid),
                )
                .await
            {
                if r.pointer("/result/value").and_then(|v| v.as_str()) == Some("dom") {
                    return Ok(());
                }
            }
        }
        let (code, vk, txt) = match key {
            "Enter" => ("Enter", 13, "\r"),
            "Backspace" => ("Backspace", 8, ""),
            "Tab" => ("Tab", 9, ""),
            "Escape" => ("Escape", 27, ""),
            _ => return Ok(()),
        };
        let r1 = conn
            .call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyDown", "key": key, "code": code, "windowsVirtualKeyCode": vk, "text": txt}),
                Some(&psid),
            )
            .await;
        let r2 = conn
            .call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk}),
                Some(&psid),
            )
            .await;
        if r1.is_err() || r2.is_err() {
            *guard = None;
            return Err("send_key failed".to_string());
        }
        Ok(())
    }

    pub async fn go_back(&self, port: u16) -> Result<String, String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        match conn
            .call("Page.getNavigationHistory", json!({}), Some(&psid))
            .await
        {
            Ok(hist) => {
                let cur = hist
                    .get("currentIndex")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if cur > 0 {
                    if let Some(entry_id) = hist
                        .pointer(&format!("/entries/{}/id", cur - 1))
                        .and_then(|v| v.as_i64())
                    {
                        let _ = conn
                            .call(
                                "Page.navigateToHistoryEntry",
                                json!({"entryId": entry_id}),
                                Some(&psid),
                            )
                            .await;
                        conn.iframe_sid = None;
                        return Ok("history_back".to_string());
                    }
                }
                // 通用化：沒有上一頁時不再硬跳特定遊戲首頁，改送 Escape 關閉可能的彈窗。
            }
            Err(e) => {
                *guard = None;
                return Err(e);
            }
        }
        let _ = conn
            .call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}),
                Some(&psid),
            )
            .await;
        let _ = conn
            .call(
                "Input.dispatchKeyEvent",
                json!({"type": "keyUp", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}),
                Some(&psid),
            )
            .await;
        Ok("escape".to_string())
    }

    pub async fn reload(&self, port: u16) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        if let Err(e) = conn
            .call("Page.reload", json!({"ignoreCache": false}), Some(&psid))
            .await
        {
            *guard = None;
            return Err(e);
        }
        conn.iframe_sid = None;
        Ok(())
    }

    pub async fn set_fps(&self, port: u16, fps: u16) -> Result<(), String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        let js = format!(
            "(function(){{var w=window;try{{if(typeof cc==='undefined'&&w.frames&&w.frames[0]&&w.frames[0].cc)w=w.frames[0];}}catch(e){{}} if(w.__fufuSetFps)w.__fufuSetFps({0}); else if(w.cc&&w.cc.game)w.cc.game.setFrameRate({0}); return 'ok';}})()",
            fps
        );
        let psid = conn.page_sid.clone();
        if let Err(e) = conn
            .call("Runtime.evaluate", json!({"expression": js}), Some(&psid))
            .await
        {
            *guard = None;
            return Err(e);
        }
        if let Some(isid) = conn.ensure_iframe_attached().await {
            if conn
                .call("Runtime.evaluate", json!({"expression": js}), Some(&isid))
                .await
                .is_err()
            {
                conn.iframe_sid = None;
            }
        }
        Ok(())
    }

    /// 🔓 物理根治「腳本／錄製執行到一半被緊急叫停後，畫面卡死完全無法觸碰點擊」：
    /// 強制對 Chromium Input 狀態機送出 `touchCancel` + `touchEnd` 清空懸空手指，
    /// 並同步向遊戲 iframe `<canvas>` 補發 `touchcancel` 歸零 Cocos 內部觸控表！
    pub async fn release_stuck_touch(&self, port: u16) {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            match timeout(Duration::from_millis(1500), self.connect_port(port)).await {
                Ok(Ok(c)) => *guard = Some(c),
                _ => return,
            }
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        // 1. 解除 Chromium 瀏覽器層殘留的未結束 touchStart 手勢（首呼失敗立即清壞連線退出，絕不拖慢其他機台！）
        if timeout(
            Duration::from_millis(1500),
            conn.call(
                "Input.dispatchTouchEvent",
                json!({"type": "touchCancel", "touchPoints": []}),
                Some(&psid),
            ),
        )
        .await
        .map(|r| r.is_err())
        .unwrap_or(true)
        {
            *guard = None;
            return;
        }
        let _ = timeout(
            Duration::from_millis(1500),
            conn.call(
                "Input.dispatchTouchEvent",
                json!({"type": "touchEnd", "touchPoints": []}),
                Some(&psid),
            ),
        )
        .await;
        // 2. 同步解除遊戲引擎（Cocos / FairyGUI）層殘留的活躍觸控點與鼠標鎖定
        let clear_js = r#"(()=>{try{const c=document.querySelector('canvas');if(c){const t=new Touch({identifier:1,target:c,clientX:1,clientY:1,pageX:1,pageY:1,screenX:1,screenY:1,radiusX:1,radiusY:1,force:0});c.dispatchEvent(new TouchEvent('touchcancel',{bubbles:true,cancelable:true,view:window,touches:[],targetTouches:[],changedTouches:[t]}));}window.dispatchEvent(new Event('mouseup'));}catch(e){}})()"#;
        if let Some(isid) = conn.ensure_iframe_attached().await {
            let _ = timeout(
                Duration::from_millis(1500),
                conn.call("Runtime.evaluate", json!({"expression": clear_js}), Some(&isid)),
            )
            .await;
        }
    }

    pub async fn health(&self, port: u16) -> HealthInfo {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            match self.connect_port(port).await {
                Ok(c) => *guard = Some(c),
                Err(e) => {
                    return HealthInfo {
                        online: false,
                        title: String::new(),
                        url: String::new(),
                        hidden: true,
                        cc_frames: -1,
                        target_fps: 0,
                        fgui: false,
                        error: e,
                    };
                }
            }
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        let p_eval = conn
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": "JSON.stringify({title:document.title,url:location.href,hidden:document.hidden})",
                    "returnByValue": true
                }),
                Some(&psid),
            )
            .await;

        let p_json = match p_eval {
            Ok(v) => v
                .pointer("/result/value")
                .and_then(|s| s.as_str())
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(json!({})),
            Err(e) => {
                *guard = None;
                return HealthInfo {
                    online: false,
                    title: String::new(),
                    url: String::new(),
                    hidden: true,
                    cc_frames: -1,
                    target_fps: 0,
                    fgui: false,
                    error: e,
                };
            }
        };

        // 若還沒 attach iframe，嘗試補 attach（登入進遊戲後才會出現）
        if conn.iframe_sid.is_none() {
            if let Ok(tlist) = conn.call("Target.getTargets", json!({}), None).await {
                if let Some(arr) = tlist.get("targetInfos").and_then(|v| v.as_array()) {
                    for t in arr {
                        if t.get("type").and_then(|v| v.as_str()) == Some("iframe") {
                            let u = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
                            if u.starts_with("http://") || u.starts_with("https://") {
                                if let Some(tid) = t.get("targetId").and_then(|v| v.as_str()) {
                                    if let Ok(ia) = conn
                                        .call(
                                            "Target.attachToTarget",
                                            json!({"targetId": tid, "flatten": true}),
                                            None,
                                        )
                                        .await
                                    {
                                        conn.iframe_sid = ia
                                            .get("sessionId")
                                            .and_then(|v| v.as_str())
                                            .map(|s| s.to_string());
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut cc_frames = -1i64;
        let mut target_fps = 10i64;
        let mut fgui = false;
        if let Some(isid) = conn.iframe_sid.clone() {
            let js = r#"(function(){var w=window;try{if(typeof cc==='undefined'&&w.frames&&w.frames[0]&&w.frames[0].cc)w=w.frames[0];}catch(e){}return JSON.stringify({f:(w.cc&&w.cc.director)?w.cc.director.getTotalFrames():-1,fps:(w.cc&&w.cc.game)?w.cc.game.getFrameRate():0,fg:typeof w.fgui!=='undefined'});})()"#;
            match conn
                .call(
                    "Runtime.evaluate",
                    json!({"expression": js, "returnByValue": true}),
                    Some(&isid),
                )
                .await
            {
                Ok(iv) => {
                    if let Some(s) = iv.pointer("/result/value").and_then(|x| x.as_str()) {
                        if let Ok(j) = serde_json::from_str::<Value>(s) {
                            cc_frames = j.get("f").and_then(|x| x.as_i64()).unwrap_or(-1);
                            target_fps = j.get("fps").and_then(|x| x.as_i64()).unwrap_or(10);
                            fgui = j.get("fg").and_then(|x| x.as_bool()).unwrap_or(false);
                        }
                    }
                }
                Err(_) => {
                    conn.iframe_sid = None;
                }
            }
        }

        HealthInfo {
            online: true,
            title: p_json
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            url: p_json
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            hidden: p_json
                .get("hidden")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            cc_frames,
            target_fps,
            fgui,
            error: String::new(),
        }
    }

    /// 🦊 芙芙Link 毫秒級即時跟手觸控（touchStart / touchMove / touchEnd 走 send_only 零往返阻塞，驗證有限座標防 NaN！）
    pub async fn touch_event_ratio(
        &self,
        port: u16,
        phase: &str,
        fx: f64,
        fy: f64,
    ) -> Result<(), String> {
        if !fx.is_finite() || !fy.is_finite() {
            return Err("invalid non-finite coordinates".to_string());
        }
        let cdp_type = match phase {
            "start" => "touchStart",
            "move" => "touchMove",
            "end" => "touchEnd",
            _ => return Err("unknown touch phase".to_string()),
        };
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        if phase == "start" {
            conn.refresh_vp_if_stale().await;
        }
        let psid = conn.page_sid.clone();
        let params = if cdp_type == "touchEnd" {
            json!({"type": "touchEnd", "touchPoints": []})
        } else {
            let game_w = (conn.vp_w - conn.sidebar_w).max(100.0);
            let x = ((fx.clamp(0.0, 1.0) * game_w).clamp(1.0, (game_w - 3.0).max(1.0)) * 10.0)
                .round()
                / 10.0;
            let y = ((fy.clamp(0.0, 1.0) * conn.vp_h).clamp(1.0, (conn.vp_h - 2.0).max(1.0))
                * 10.0)
                .round()
                / 10.0;
            json!({
                "type": cdp_type,
                "touchPoints": [{"x": x, "y": y, "id": 1, "radiusX": 1, "radiusY": 1, "force": 1}]
            })
        };
        if let Err(e) = conn
            .send_only("Input.dispatchTouchEvent", params, Some(&psid))
            .await
        {
            *guard = None;
            return Err(e);
        }
        Ok(())
    }

    /// 讀取該台目前純遊戲區寬度佔比（供 WindowCapturer 按真實比例裁切，高 DPI 零誤差！）
    pub async fn get_game_ratio(&self, port: u16) -> f64 {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            if let Ok(c) = self.connect_port(port).await {
                *guard = Some(c);
            } else {
                return 0.88043;
            }
        }
        let conn = guard.as_mut().unwrap();
        conn.refresh_vp_if_stale().await;
        if conn.vp_w > 80.0 {
            ((conn.vp_w - conn.sidebar_w) / conn.vp_w).clamp(0.5, 1.0)
        } else {
            1.0
        }
    }

    /// 統一套用真高清視窗策略（跨 H.264 / Screencast 共享同一份原始座標，絕不互踩遺失！）
    pub async fn apply_hd_tier(&self, idx: u16, hd_tier: u8) {
        let port = 19200 + idx;
        let mut map = self.hd_bounds.lock().await;
        match hd_tier {
            0 => {
                if let Some(saved) = map.remove(&idx) {
                    drop(map);
                    self.restore_window_bounds(port, &saved).await;
                }
            }
            1 | 2 => {
                let (tw, th) = if hd_tier == 2 { (580, 960) } else { (500, 820) };
                let existing_orig = map.get(&idx).cloned();
                drop(map);
                if let Some(ref orig) = existing_orig {
                    // 已有原始紀錄：若從超清縮回高清，先歸位再精準套目標尺寸
                    if hd_tier == 1 {
                        self.restore_window_bounds(port, orig).await;
                    }
                }
                if let Ok(Some(orig)) = self.expand_window_for_hd(port, tw, th).await {
                    let mut map2 = self.hd_bounds.lock().await;
                    map2.entry(idx).or_insert(orig);
                }
            }
            _ => {}
        }
    }

    /// 還原單台被真高清放大的視窗到最原始的桌面位置與尺寸
    pub async fn restore_hd_window(&self, idx: u16) {
        let saved = { self.hd_bounds.lock().await.remove(&idx) };
        if let Some(s) = saved {
            self.restore_window_bounds(19200 + idx, &s).await;
        }
    }

    /// 關閉核心或緊急停止時，一次還原全部暫時放大中的遊戲視窗
    pub async fn restore_all_hd_windows(&self) {
        let all: Vec<(u16, SavedWindowBounds)> = {
            let mut map = self.hd_bounds.lock().await;
            map.drain().collect()
        };
        for (idx, saved) in all {
            self.restore_window_bounds(19200 + idx, &saved).await;
        }
    }

    /// 🦊 芙芙Link 真高清模式：暫時把被觀看視窗放大至高解析度（讓 Cocos WebGL 畫布原生重繪 3~4 倍像素，徹底告別糊字！），
    /// 支援多螢幕 availLeft/availTop，並回傳原始座標與尺寸供還原！
    pub async fn expand_window_for_hd(
        &self,
        port: u16,
        target_w: i64,
        target_h: i64,
    ) -> Result<Option<SavedWindowBounds>, String> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect_port(port).await?);
        }
        let conn = guard.as_mut().unwrap();
        let psid = conn.page_sid.clone();
        let tinfo = conn
            .call("Target.getTargetInfo", json!({}), Some(&psid))
            .await?;
        let tid = tinfo
            .pointer("/targetInfo/targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "找不到 targetId".to_string())?
            .to_string();

        let winfo = conn
            .call("Browser.getWindowForTarget", json!({"targetId": tid}), None)
            .await?;
        let window_id = winfo
            .get("windowId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "找不到 windowId".to_string())?;
        let state = winfo
            .pointer("/bounds/windowState")
            .and_then(|v| v.as_str())
            .unwrap_or("normal");
        if state != "normal" {
            return Ok(None);
        }
        let orig_left = winfo.pointer("/bounds/left").and_then(|v| v.as_i64()).unwrap_or(0);
        let orig_top = winfo.pointer("/bounds/top").and_then(|v| v.as_i64()).unwrap_or(0);
        let orig_w = winfo.pointer("/bounds/width").and_then(|v| v.as_i64()).unwrap_or(384);
        let orig_h = winfo.pointer("/bounds/height").and_then(|v| v.as_i64()).unwrap_or(516);

        if orig_w >= target_w && orig_h >= target_h {
            return Ok(None);
        }

        // 讀取該視窗所在螢幕的可用範圍（支援副螢幕 availLeft / availTop，不強拉回主螢幕！）
        let mut avail_l: i64 = 0;
        let mut avail_t: i64 = 0;
        let mut avail_w: i64 = 1920;
        let mut avail_h: i64 = 1040;
        if let Ok(sr) = conn
            .call(
                "Runtime.evaluate",
                json!({"expression": "[screen.availLeft||0, screen.availTop||0, screen.availWidth, screen.availHeight]", "returnByValue": true}),
                Some(&psid),
            )
            .await
        {
            if let Some(arr) = sr.pointer("/result/value").and_then(|v| v.as_array()) {
                if let (Some(al), Some(at), Some(aw), Some(ah)) = (
                    arr.first().and_then(|x| x.as_i64()),
                    arr.get(1).and_then(|x| x.as_i64()),
                    arr.get(2).and_then(|x| x.as_i64()),
                    arr.get(3).and_then(|x| x.as_i64()),
                ) {
                    if aw >= 800 && ah >= 600 {
                        avail_l = al;
                        avail_t = at;
                        avail_w = aw;
                        avail_h = ah;
                    }
                }
            }
        }

        let max_safe_h = ((avail_h * 88) / 100).min(avail_h - 40).max(560);
        let new_h = target_h.min(max_safe_h);
        let new_w = target_w.min((avail_w - 40).max(400));
        let max_left = avail_l + avail_w - new_w;
        let max_top = avail_t + avail_h - new_h;
        let new_left = orig_left.clamp(avail_l, max_left.max(avail_l));
        let new_top = orig_top.clamp(avail_t, max_top.max(avail_t));

        conn.call(
            "Browser.setWindowBounds",
            json!({
                "windowId": window_id,
                "bounds": { "left": new_left, "top": new_top, "width": new_w, "height": new_h }
            }),
            None,
        )
        .await?;
        // 變形後 500ms 內強制重讀視口不吃舊快取，確保任何瞬間點擊都 0 偏移！
        conn.vp_at = Instant::now() - Duration::from_secs(10);
        conn.vp_dirty_until = Instant::now() + Duration::from_millis(500);

        Ok(Some(SavedWindowBounds {
            window_id,
            left: orig_left,
            top: orig_top,
            width: orig_w,
            height: orig_h,
        }))
    }

    /// 還原桌面視窗到進入真高清模式前的精準位置與大小
    pub async fn restore_window_bounds(&self, port: u16, saved: &SavedWindowBounds) {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        if guard.is_none() {
            if let Ok(c) = self.connect_port(port).await {
                *guard = Some(c);
            } else {
                return;
            }
        }
        let conn = guard.as_mut().unwrap();
        let _ = conn
            .call(
                "Browser.setWindowBounds",
                json!({
                    "windowId": saved.window_id,
                    "bounds": {
                        "left": saved.left,
                        "top": saved.top,
                        "width": saved.width,
                        "height": saved.height
                    }
                }),
                None,
            )
            .await;
        conn.vp_at = Instant::now() - Duration::from_secs(10);
        conn.vp_dirty_until = Instant::now() + Duration::from_millis(500);
    }

    /// 偵測該台目前游標是否正停在網頁或遊戲跨站 iframe 內的文字輸入框（自動補 attach iframe 並截斷超長 placeholder！）
    pub async fn detect_active_input(&self, port: u16) -> Option<(String, String)> {
        let slot = self.get_slot(port).await;
        let mut guard = slot.lock().await;
        let conn = guard.as_mut()?;
        let js = r#"(()=>{
          const chk=(doc)=>{
            try{
              const el=doc&&doc.activeElement;
              if(!el)return null;
              if(el.tagName==='INPUT'||el.tagName==='TEXTAREA'||el.isContentEditable){
                const t=(el.type||'text').toLowerCase();
                if(['checkbox','radio','button','submit','range','hidden'].includes(t))return null;
                return [t==='password'?'password':'text', String(el.placeholder||'').slice(0,80)];
              }
            }catch(e){}
            return null;
          };
          let r=chk(document);
          if(r)return r;
          const ifr=document.querySelector('iframe');
          if(ifr){try{r=chk(ifr.contentDocument);if(r)return r;}catch(e){}}
          return null;
        })()"#;
        let psid = conn.page_sid.clone();
        if let Ok(v) = conn
            .call(
                "Runtime.evaluate",
                json!({"expression": js, "returnByValue": true}),
                Some(&psid),
            )
            .await
        {
            if let Some(arr) = v.pointer("/result/value").and_then(|x| x.as_array()) {
                let kind = arr.first().and_then(|x| x.as_str()).unwrap_or("text").to_string();
                let ph: String = arr
                    .get(1)
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(80)
                    .collect();
                return Some((kind, ph));
            }
        }
        // 自動補 attach 跨站遊戲 iframe（登入後載入的聊天／改名輸入框 100% 偵測得到！）
        if let Some(isid) = conn.ensure_iframe_attached().await {
            let js_if = r#"(()=>{
              const chk=(w)=>{
                try{
                  const el=w&&w.document&&w.document.activeElement;
                  if(el&&(el.tagName==='INPUT'||el.tagName==='TEXTAREA'||el.isContentEditable)){
                    const t=(el.type||'text').toLowerCase();
                    if(!['checkbox','radio','button','submit','range','hidden'].includes(t)){
                      return [t==='password'?'password':'text', String(el.placeholder||'').slice(0,80)];
                    }
                  }
                }catch(e){}
                return null;
              };
              let r=chk(window);
              if(r)return r;
              try{if(window.frames&&window.frames[0])return chk(window.frames[0]);}catch(e){}
              return null;
            })()"#;
            match conn
                .call(
                    "Runtime.evaluate",
                    json!({"expression": js_if, "returnByValue": true}),
                    Some(&isid),
                )
                .await
            {
                Ok(v) => {
                    if let Some(arr) = v.pointer("/result/value").and_then(|x| x.as_array()) {
                        let kind = arr.first().and_then(|x| x.as_str()).unwrap_or("text").to_string();
                        let ph: String = arr
                            .get(1)
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .chars()
                            .take(80)
                            .collect();
                        return Some((kind, ph));
                    }
                }
                Err(_) => {
                    conn.iframe_sid = None;
                }
            }
        }
        None
    }

    /// 🦊 芙芙Link 專用：開啟獨立非阻塞 CDP `Page.startScreencast` 主動推流連線
    /// - 獨立 WebSocket 不佔用 CdpPool 指令鎖（觸控／自動化腳本／同步完全零競爭）
    /// - 全程不帶 clip（徹底免疫 Chromium 158 視口抖動／邊框閃爍）
    /// - 透過 `watch::Sender` 實現 Latest-Frame-Wins（慢網不堆幀、零累積延遲）
    pub async fn run_screencast_session(
        port: u16,
        quality: u8,
        every_nth: u8,
        tx: tokio::sync::watch::Sender<Option<Arc<ScreencastFrame>>>,
        stop: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let mut conn = CdpConn::connect(port, false).await?;
        conn.refresh_vp_if_stale().await;
        let psid = conn.page_sid.clone();
        let mut game_ratio = if conn.vp_w > 80.0 {
            ((conn.vp_w - conn.sidebar_w) / conn.vp_w).clamp(0.5, 1.0)
        } else {
            1.0
        };
        let q = quality.clamp(35, 96);
        let nth = every_nth.clamp(1, 4);
        let mut seq: u64 = 0;

        // 1. 先補推一張靜態首幀，讓訪客進房 40ms 內立刻看到畫面（就算遊戲當下完全靜止也不會黑屏乾等）
        if let Ok(shot) = conn
            .call(
                "Page.captureScreenshot",
                json!({"format": "jpeg", "quality": q, "fromSurface": true}),
                Some(&psid),
            )
            .await
        {
            if let Some(b64) = shot.get("data").and_then(|v| v.as_str()) {
                if let Ok(jpeg) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    seq += 1;
                    let _ = tx.send(Some(Arc::new(ScreencastFrame {
                        jpeg,
                        game_ratio,
                        seq,
                    })));
                }
            }
        }

        // 2. 啟動 Chrome 原生 Page.startScreencast 主動推流
        conn.call(
            "Page.startScreencast",
            json!({
                "format": "jpeg",
                "quality": q,
                "everyNthFrame": nth
            }),
            Some(&psid),
        )
        .await?;

        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            if stop.load(Ordering::Relaxed) || tx.receiver_count() == 0 {
                break;
            }
            tokio::select! {
                _ = tick.tick() => {
                    if stop.load(Ordering::Relaxed) || tx.receiver_count() == 0 {
                        break;
                    }
                }
                maybe_msg = conn.ws.next() => {
                    match maybe_msg {
                        Some(Ok(Message::Text(txt))) => {
                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                if v.get("method").and_then(|m| m.as_str()) == Some("Page.screencastFrame") {
                                    if let Some(params) = v.get("params") {
                                        if let Some(sid_num) = params.get("sessionId").and_then(|x| x.as_i64()) {
                                            // 立刻 ACK 讓 Chrome 無間斷持續推下一幀
                                            let _ = conn.send_only(
                                                "Page.screencastFrameAck",
                                                json!({"sessionId": sid_num}),
                                                Some(&psid),
                                            ).await;
                                        }
                                        if let Some(dw) = params.pointer("/metadata/deviceWidth").and_then(|x| x.as_f64()) {
                                            if dw > 80.0 {
                                                game_ratio = ((dw - conn.sidebar_w) / dw).clamp(0.5, 1.0);
                                            }
                                        }
                                        if let Some(b64) = params.get("data").and_then(|x| x.as_str()) {
                                            if let Ok(jpeg) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                                seq += 1;
                                                let _ = tx.send(Some(Arc::new(ScreencastFrame {
                                                    jpeg,
                                                    game_ratio,
                                                    seq,
                                                })));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }

        // 3. 優雅停止推流，絕不在 Chrome 留下殘留 screencast！
        let _ = conn
            .send_only("Page.stopScreencast", json!({}), Some(&psid))
            .await;
        Ok(())
    }
}
