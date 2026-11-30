#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod asset_cache;
mod cdp;
#[allow(dead_code)]
mod cdp_inject;
mod cdp_worker;
mod h264_stream;
mod ldrecord;
mod manager;
mod proxy;
mod recorder;
mod scripts;
mod share;
mod virtual_cdp_proxy;
mod winapi;

use axum::{
    extract::{
        ws::{Message as WsMsg, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path, Query, Request, State,
    },
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use asset_cache::AssetCache;
use cdp::CdpPool;
use cdp_worker::{CdpWorkerPool, WorkerRuntimeConfig};
use futures_util::{SinkExt, StreamExt};
use h264_stream::{encode_h264_ws_frame, H264Frame, H264StreamHub, H264Subscription};
use ldrecord::{fufu_records_dir, ld_records_dir, LdRecordPlayer, MergeItem, PlayOptions};
use manager::{BrowserManager, InstanceConfig, SyncGroup};
use proxy::WanRoute;
use recorder::Recorder;
use scripts::ScriptRunner;
use share::{encode_ws_binary_frame, FrameHub, ScreencastHub, ShareManager, TunnelManager};
use virtual_cdp_proxy::VirtualCdpHub;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Mutex as AsyncMutex, RwLock, Semaphore};
use tokio::time::{sleep, Duration};

const UI_HTML: &str = include_str!("ui.html");
const DOCK_HTML: &str = include_str!("dock.html");
const SHARE_HTML: &str = include_str!("share.html");
const WEB_PORT: u16 = 19888;

const ALLOWED_ORIGINS: &[&str] = &[
    "http://127.0.0.1:19888",
    "http://localhost:19888",
];

const PWA_MANIFEST: &str = r##"{
  "name": "🦊 芙芙Link 遠端多開控台",
  "short_name": "芙芙Link",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#0b0f17",
  "theme_color": "#0b0f17"
}"##;

const LOGIN_HTML: &str = r##"<!DOCTYPE html>
<html lang="zh-Hant">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no" />
<meta name="apple-mobile-web-app-capable" content="yes" />
<link rel="manifest" href="/manifest.webmanifest" />
<title>🦊 芙芙遠端安全驗證</title>
<style>
  body { margin:0; height:100vh; display:flex; align-items:center; justify-content:center; background:#0b0f17; color:#e6edf3; font-family:"Segoe UI","Microsoft JhengHei",sans-serif; }
  .box { width:90%; max-width:340px; background:#131924; border:1px solid #263247; border-radius:16px; padding:24px; box-shadow:0 12px 36px rgba(0,0,0,.5); text-align:center; }
  h2 { margin:0 0 8px; font-size:20px; }
  p { margin:0 0 18px; font-size:13px; color:#8b9bb4; }
  input { width:100%; box-sizing:border-box; padding:11px 12px; border-radius:10px; border:1px solid #334155; background:#1d2636; color:#fff; font-size:15px; margin-bottom:12px; text-align:center; letter-spacing:2px; }
  button { width:100%; padding:11px; border-radius:10px; border:none; background:linear-gradient(135deg,#0284c7,#7c3aed); color:#fff; font-size:15px; font-weight:700; cursor:pointer; }
  .err { color:#f87171; font-size:12px; margin-top:10px; min-height:18px; }
</style>
</head>
<body>
  <div class="box">
    <h2>🦊 芙芙遠端控台</h2>
    <p>外網加密連線保護中，請輸入遠端通行碼（記住 30 天）</p>
    <input id="pw" type="password" placeholder="輸入通行碼" autofocus onkeydown="if(event.key==='Enter') go()" />
    <button onclick="go()">解鎖進入</button>
    <div class="err" id="err"></div>
  </div>
<script>
async function go() {
  const r = await fetch('/api/login', {
    method: 'POST',
    headers: {'Content-Type':'application/json'},
    body: JSON.stringify({ password: document.getElementById('pw').value })
  });
  const d = await r.json();
  if (d.ok) location.reload();
  else document.getElementById('err').textContent = d.error || '通行碼錯誤，請再試一次';
}
</script>
</body>
</html>"##;

struct AppState {
    mgr: Arc<RwLock<BrowserManager>>,
    wans: Arc<RwLock<Vec<WanRoute>>>,
    cdp: Arc<CdpPool>,
    asset_cache: Arc<AssetCache>,
    workers: Arc<CdpWorkerPool>,
    vcdp: Arc<VirtualCdpHub>,
    scripts: Arc<ScriptRunner>,
    rec: Arc<Recorder>,
    ldrec: Arc<LdRecordPlayer>,
    sync_map: Arc<RwLock<HashMap<u16, Vec<u16>>>>,
    recent_viewed: Arc<RwLock<HashMap<u16, Instant>>>,
    batch_cancel: Arc<RwLock<Arc<AtomicBool>>>,
    /// 批次佇列暫停旗標：暫停所選時，還沒開跑的台也不會被佇列偷偷補上。
    batch_pause: Arc<AtomicBool>,
    accounts_lock: Arc<AsyncMutex<()>>,
    pool_launch_locks: Arc<AsyncMutex<HashMap<u16, Arc<AsyncMutex<()>>>>>,
    login_fails: Arc<AsyncMutex<HashMap<IpAddr, (u32, Instant)>>>,
    guest_fails: Arc<AsyncMutex<HashMap<IpAddr, (u32, Instant)>>>,
    guest_ws_sem: Arc<Semaphore>,
    guest_shot_sem: Arc<Semaphore>,
    guest_ctrl_sem: Arc<Semaphore>,
    hardware: Arc<RwLock<winapi::HardwareProfile>>,
    shares: Arc<ShareManager>,
    frames: Arc<FrameHub>,
    screencast: Arc<ScreencastHub>,
    h264: Arc<H264StreamHub>,
    tunnel: Arc<TunnelManager>,
    base_dir: PathBuf,
    remote_pass: String,
    session_token: String,
}

#[derive(Deserialize)]
struct IdsReq {
    ids: Vec<u16>,
}

#[derive(Deserialize)]
struct AutomationToggleReq {
    ids: Vec<u16>,
    /// `"script"` / `"record"`；省略代表兩種引擎都處理（手機主控台的合一按鈕）。
    #[serde(default)]
    engine: Option<String>,
}

#[derive(Deserialize)]
struct ConfigUpdateReq {
    idx: u16,
    note: Option<String>,
    wan: Option<u16>,
    custom_proxy: Option<String>,
    fps: Option<u16>,
    low_dpr: Option<bool>,
    use_igpu: Option<bool>,
    url: Option<String>,
}

#[derive(Deserialize)]
struct FpsBatchReq {
    ids: Vec<u16>,
    fps: u16,
}

#[derive(Deserialize)]
struct LowDprBatchReq {
    ids: Vec<u16>,
    low_dpr: bool,
}

#[derive(Deserialize)]
struct IgpuBatchReq {
    ids: Vec<u16>,
    use_igpu: bool,
}

#[derive(Deserialize)]
struct TileReq {
    cols: Option<usize>,
    auto_fit: Option<bool>,
}

#[derive(Deserialize)]
struct SettingsPatchReq {
    mute_audio: Option<bool>,
    batch_interval_ms: Option<u64>,
    win_preset: Option<String>,
    tile_cols: Option<usize>,
    max_concurrent_scripts: Option<usize>,
    watchdog_enabled: Option<bool>,
    layout_mode: Option<String>,
    sync_groups: Option<Vec<SyncGroup>>,
    listen_lan: Option<bool>,
    block_trackers: Option<bool>,
    group_taskbar: Option<bool>,
    auto_bg_fps: Option<bool>,
    bg_fps: Option<u16>,
    shared_cache: Option<bool>,
    use_chromium: Option<bool>,
    shared_gpu_pool: Option<bool>,
}

#[derive(Deserialize)]
struct WinVisReq {
    show: bool,
}

#[derive(Deserialize)]
struct LdRecPlayReq {
    ids: Vec<u16>,
    file_name: String,
    loop_mode: Option<String>,
    loops: Option<u16>,
    duration_min: Option<u32>,
    loop_interval_ms: Option<u64>,
    speed: Option<f64>,
    strip_chrome_bar: Option<bool>,
    top_bar_pct: Option<f64>,
    offset_x_pct: Option<f64>,
    offset_y_pct: Option<f64>,
    aspect_fit: Option<bool>,
    show_dot: Option<bool>,
    transcribe: Option<bool>,
    swipe_scale: Option<f64>,
}

#[derive(Deserialize)]
struct LdRecStopSaveReq {
    idx: u16,
    name: Option<String>,
}

#[derive(Deserialize)]
struct LdRecMergeReq {
    items: Vec<MergeItem>,
    out_name: String,
}

#[derive(Deserialize)]
struct LdRecRenameReq {
    old_name: String,
    new_name: String,
}

#[derive(Deserialize)]
struct LdRecFileReq {
    file_name: String,
    new_name: Option<String>,
}

#[derive(Deserialize)]
struct LdRecOpenDirReq {
    #[serde(default)]
    which: String,
}

#[derive(Deserialize)]
struct BatchScriptReq {
    ids: Vec<u16>,
    script_id: usize,
    #[serde(default)]
    params: HashMap<String, String>,
    max_concurrent: Option<usize>,
}

#[derive(Deserialize)]
struct BatchPauseReq {
    #[serde(default)]
    paused: bool,
}

#[derive(Deserialize)]
struct TapReq {
    targets: Vec<u16>,
    fx: f64,
    fy: f64,
}

#[derive(Deserialize)]
struct SwipeReq {
    targets: Vec<u16>,
    fx1: f64,
    fy1: f64,
    fx2: f64,
    fy2: f64,
}

#[derive(Deserialize)]
struct TextReq {
    idx: u16,
    text: String,
}

#[derive(Deserialize)]
struct KeyReq {
    idx: u16,
    key: String,
}

#[derive(Deserialize)]
struct IdReq {
    idx: u16,
}

#[derive(Deserialize)]
struct AddReq {
    idx: u16,
    note: Option<String>,
    wan: Option<u16>,
    custom_proxy: Option<String>,
    url: Option<String>,
}

#[derive(Deserialize)]
struct ScriptRunReq {
    ids: Vec<u16>,
    script_id: usize,
    #[serde(default)]
    params: HashMap<String, String>,
    #[serde(default)]
    read_only: bool,
}

async fn api_scripts_list(State(st): State<Arc<AppState>>) -> Json<Value> {
    let defs = st.scripts.load_scripts();
    let tasks = st.scripts.summaries().await;
    Json(json!({ "scripts": defs, "tasks": tasks }))
}

async fn api_script_run(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ScriptRunReq>,
) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = mgr_arc.blocking_read().list_status();
    })
    .await;

    let mut results = Vec::new();
    for idx in req.ids {
        match st
            .scripts
            .run_script(idx, req.script_id, req.params.clone(), req.read_only)
            .await
        {
            Ok(msg) => results.push(json!({"idx": idx, "ok": true, "msg": msg})),
            Err(err) => results.push(json!({"idx": idx, "ok": false, "err": err})),
        }
    }
    Json(json!({"ok": true, "results": results}))
}

async fn api_script_stop(State(st): State<Arc<AppState>>, Json(req): Json<IdsReq>) -> Json<Value> {
    let ids = req.ids;
    for &idx in &ids {
        let _ = st.scripts.stop_for_idx(idx).await;
    }
    // 🔓 腳本急停後 60ms 逐台並發解鎖可能卡在 touchStart 的殘留手指，絕不互相拖慢！
    for idx in ids {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            cdp.release_stuck_touch(19200 + idx).await;
        });
    }
    Json(json!({"ok": true}))
}

async fn api_script_log(State(st): State<Arc<AppState>>, Path(idx): Path<u16>) -> Json<Value> {
    Json(st.scripts.get_log(idx).await)
}

// ⏸ 統一暫停／續跑：不管目前跑的是 Python 教本還是 .record 錄製，一鍵凍結／接續。
async fn api_automation_pause(
    State(st): State<Arc<AppState>>,
    Json(req): Json<IdsReq>,
) -> Json<Value> {
    let mut results = Vec::new();
    for idx in req.ids {
        let script = st.scripts.pause_for_idx(idx).await;
        let record = st.ldrec.pause(idx).await;
        if script || record {
            let cdp = st.cdp.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(60)).await;
                cdp.release_stuck_touch(19200 + idx).await;
            });
        }
        results.push(json!({"idx": idx, "script": script, "record": record}));
    }
    Json(json!({"ok": true, "results": results}))
}

async fn api_automation_resume(
    State(st): State<Arc<AppState>>,
    Json(req): Json<IdsReq>,
) -> Json<Value> {
    let mut results = Vec::new();
    for idx in req.ids {
        let script = st.scripts.resume_for_idx(idx).await;
        let record = st.ldrec.resume(idx).await;
        results.push(json!({"idx": idx, "script": script, "record": record}));
    }
    Json(json!({"ok": true, "results": results}))
}

async fn api_automation_toggle_pause(
    State(st): State<Arc<AppState>>,
    Json(req): Json<AutomationToggleReq>,
) -> Json<Value> {
    let scope_script = req.engine.as_deref() != Some("record");
    let scope_record = req.engine.as_deref() != Some("script");
    let mut results = Vec::new();
    for idx in req.ids {
        let (s_running, s_paused, s_name) = st.scripts.state(idx).await;
        let r_playing = st.ldrec.is_playing(idx).await;
        let r_paused = st.ldrec.is_paused(idx).await;
        let any_running = (scope_script && s_running) || (scope_record && r_playing);
        let any_paused = (scope_script && s_paused) || (scope_record && r_paused);
        // 只對「該引擎目前的方向」動作：已暫停的續跑、還在跑的暫停。
        // 絕不能因為另一個引擎已暫停，就把正在跑的引擎反向續跑。
        let script = if scope_script && s_running {
            if s_paused { st.scripts.resume_for_idx(idx).await } else { st.scripts.pause_for_idx(idx).await }
        } else { false };
        let record = if scope_record && r_playing {
            if r_paused { st.ldrec.resume(idx).await } else { st.ldrec.pause(idx).await }
        } else { false };
        let did_pause = (scope_script && s_running && !s_paused && script)
            || (scope_record && r_playing && !r_paused && record);
        if did_pause {
            let cdp = st.cdp.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(60)).await;
                cdp.release_stuck_touch(19200 + idx).await;
            });
        }
        results.push(json!({
            "idx": idx,
            "script": script,
            "record": record,
            "any_running": any_running,
            "was_paused": any_paused,
            "did_pause": did_pause,
            "script_name": s_name
        }));
    }
    Json(json!({"ok": true, "results": results}))
}

#[derive(Deserialize)]
struct AccountSaveReq {
    idx: u16,
    user: String,
    #[serde(default)]
    pass: String,
}

async fn api_account_get(State(st): State<Arc<AppState>>, Path(idx): Path<u16>) -> Json<Value> {
    let _guard = st.accounts_lock.lock().await;
    let p = st.base_dir.join("fufu_accounts.json");
    let res = tokio::task::spawn_blocking(move || {
        let map: HashMap<String, Value> = std::fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(rec) = map.get(&idx.to_string()) {
            let raw_pass = rec.get("pass").and_then(|v| v.as_str()).unwrap_or("");
            // 只回傳「是否有密碼」，絕不把 DPAPI 解密後的明文密碼送到 HTTP 回應／頁面 DOM。
            let has_pass = !winapi::dpapi_decrypt(raw_pass).is_empty();
            json!({
                "ok": true,
                "found": true,
                "user": rec.get("user").and_then(|v| v.as_str()).unwrap_or(""),
                "has_pass": has_pass
            })
        } else {
            json!({"ok": true, "found": false, "user": "", "has_pass": false})
        }
    })
    .await
    .unwrap_or_else(|_| json!({"ok": false, "found": false, "user": "", "has_pass": false}));
    Json(res)
}

async fn api_account_save(
    State(st): State<Arc<AppState>>,
    Json(req): Json<AccountSaveReq>,
) -> Json<Value> {
    if req.user.trim().is_empty() {
        return Json(json!({"ok": false, "err": "帳號為空"}));
    }
    let _guard = st.accounts_lock.lock().await;
    let p = st.base_dir.join("fufu_accounts.json");
    let _ = tokio::task::spawn_blocking(move || {
        let mut map: HashMap<String, Value> = std::fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let old_pass_raw = map
            .get(&req.idx.to_string())
            .and_then(|v| v.get("pass"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let final_pass_plain = if req.pass.is_empty() {
            winapi::dpapi_decrypt(&old_pass_raw)
        } else {
            req.pass
        };
        let final_pass_enc =
            winapi::dpapi_encrypt(&final_pass_plain).unwrap_or(final_pass_plain);
        map.insert(
            req.idx.to_string(),
            json!({"user": req.user.trim(), "pass": final_pass_enc}),
        );
        if let Ok(s) = serde_json::to_string_pretty(&map) {
            let _ = winapi::atomic_write(&p, s.as_bytes());
        }
    })
    .await;
    Json(json!({"ok": true}))
}

async fn api_shutdown(State(st): State<Arc<AppState>>) -> Json<Value> {
    // 先終止串流編碼器、還原動態放大視窗、終止批次排隊、虛擬 CDP 埠、外網通道與全部教本子進程，杜絕任何孤兒進程或放大視窗殘留！
    {
        let cancel = st.batch_cancel.read().await.clone();
        cancel.store(true, Ordering::SeqCst);
    }
    let h264 = st.h264.clone();
    let screencast = st.screencast.clone();
    let cdp = st.cdp.clone();
    let scripts = st.scripts.clone();
    let vcdp = st.vcdp.clone();
    let tunnel = st.tunnel.clone();
    tokio::spawn(async move {
        h264.stop_all().await;
        screencast.stop_all().await;
        cdp.restore_all_hd_windows().await;
        tunnel.stop().await;
        vcdp.stop_all().await;
        scripts.stop_all().await;
        sleep(Duration::from_millis(250)).await;
        std::process::exit(0);
    });
    Json(json!({"ok": true}))
}

#[derive(Deserialize)]
struct RecEventReq {
    idx: u16,
    kind: String,
    #[serde(default)]
    fx: f64,
    #[serde(default)]
    fy: f64,
    #[serde(default)]
    fx1: f64,
    #[serde(default)]
    fy1: f64,
    #[serde(default)]
    fx2: f64,
    #[serde(default)]
    fy2: f64,
}

#[derive(Deserialize)]
struct RecReplayReq {
    idx: u16,
    loops: Option<u16>,
}

#[derive(Deserialize)]
struct RecGenReq {
    idx: u16,
    name: String,
    #[serde(default)]
    intent: String,
    #[serde(default)]
    mode: String,
}

#[derive(Deserialize)]
struct AiCfgReq {
    api_key: Option<String>,
    model: Option<String>,
}

async fn api_rec_start(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    st.rec.start(req.idx).await;
    Json(json!({"ok": true, "recording": true}))
}

async fn api_rec_stop(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    Json(st.rec.stop(req.idx).await)
}

async fn api_rec_state(State(st): State<Arc<AppState>>, Path(idx): Path<u16>) -> Json<Value> {
    Json(st.rec.state(idx).await)
}

async fn api_rec_event(State(st): State<Arc<AppState>>, Json(req): Json<RecEventReq>) -> Json<Value> {
    let res = st
        .rec
        .push_event(
            &st.cdp,
            req.idx,
            req.kind,
            req.fx,
            req.fy,
            req.fx1,
            req.fy1,
            req.fx2,
            req.fy2,
        )
        .await;
    Json(res)
}

async fn api_rec_replay(State(st): State<Arc<AppState>>, Json(req): Json<RecReplayReq>) -> Json<Value> {
    match st
        .rec
        .smart_replay(st.cdp.clone(), req.idx, req.loops.unwrap_or(1))
        .await
    {
        Ok(cnt) => Json(json!({"ok": true, "steps": cnt})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_rec_replay_stop(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    let stopped = st.rec.stop_replay(req.idx).await;
    Json(json!({"ok": true, "stopped": stopped}))
}

async fn api_rec_generate(State(st): State<Arc<AppState>>, Json(req): Json<RecGenReq>) -> Json<Value> {
    let mode = if req.mode.trim().is_empty() {
        "auto".to_string()
    } else {
        req.mode
    };
    match st
        .rec
        .generate_ai_script(req.idx, req.name, req.intent, mode)
        .await
    {
        Ok(v) => Json(v),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_ai_config_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    let cfg = st.rec.load_ai_config();
    Json(json!({
        "has_key": !cfg.api_key.is_empty(),
        "model": cfg.model
    }))
}

async fn api_ai_config_set(State(st): State<Arc<AppState>>, Json(req): Json<AiCfgReq>) -> Json<Value> {
    let cfg = st.rec.save_ai_config(req.api_key, req.model);
    Json(json!({
        "ok": true,
        "has_key": !cfg.api_key.is_empty(),
        "model": cfg.model
    }))
}

async fn api_shot_save(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    match st.cdp.screenshot_jpeg(19200 + req.idx, 90).await {
        Ok(bytes) => {
            let shots_dir = st.base_dir.join("shots");
            let _ = std::fs::create_dir_all(&shots_dir);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let path = shots_dir.join(format!("shot-{:03}-{}.jpg", req.idx, ts));
            match std::fs::write(&path, bytes) {
                Ok(_) => Json(json!({"ok": true, "path": path.to_string_lossy()})),
                Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
            }
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_migrate(State(st): State<Arc<AppState>>, Json(req): Json<IdsReq>) -> Json<Value> {
    if req.ids.is_empty() {
        return Json(json!({"ok": false, "error": "請選擇至少一台"}));
    }
    let id_spec = req
        .ids
        .iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mig_py = st.base_dir.join("migrate_from_ld.py");
    let py = ScriptRunner::detect_python();
    let out = tokio::process::Command::new(py)
        .creation_flags(0x08000000)
        .arg(&mig_py)
        .args(["--ids", &id_spec])
        .env("PYTHONIOENCODING", "utf-8")
        .output()
        .await;
    match out {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).to_string();
            let stderr = String::from_utf8_lossy(&o.stderr).to_string();
            Json(json!({
                "ok": o.status.success(),
                "output": stdout,
                "error": stderr
            }))
        }
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

#[derive(Deserialize)]
struct SyncSetReq {
    idx: u16,
    targets: Vec<u16>,
}

#[derive(Deserialize)]
struct SyncTapReq {
    idx: u16,
    fx: f64,
    fy: f64,
}

#[derive(Deserialize)]
struct SyncSwipeReq {
    idx: u16,
    fx1: f64,
    fy1: f64,
    fx2: f64,
    fy2: f64,
}

async fn dock_page() -> Html<&'static str> {
    Html(DOCK_HTML)
}

async fn api_dock_status(State(st): State<Arc<AppState>>, Path(idx): Path<u16>) -> Json<Value> {
    let bot_running = st.scripts.is_running(idx).await;
    let rec_st = st.rec.state(idx).await;
    let ai_recording = rec_st
        .get("recording")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ai_count = rec_st
        .get("steps")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let live_st = st.ldrec.live_rec_state(idx).await;
    let ld_playing = st.ldrec.status_map().await.contains_key(&idx);
    let rec_recording = live_st.recording || ai_recording;
    let rec_count = if live_st.recording {
        live_st.actions_count
    } else {
        ai_count
    };
    let sync_count = st
        .sync_map
        .read()
        .await
        .get(&idx)
        .map(|v| v.len())
        .unwrap_or(0);
    let (layout_mode, fps) = {
        let g = st.mgr.read().await;
        (
            g.settings.layout_mode.clone(),
            g.configs.get(&idx).map(|c| c.fps).unwrap_or(10),
        )
    };
    Json(json!({
        "bot_running": bot_running || ld_playing,
        "rec_recording": rec_recording,
        "rec_count": rec_count,
        "sync_count": sync_count,
        "layout_mode": layout_mode,
        "fps": fps
    }))
}

async fn api_sync_get(State(st): State<Arc<AppState>>, Path(idx): Path<u16>) -> Json<Value> {
    let targets = st.sync_map.read().await.get(&idx).cloned().unwrap_or_default();
    Json(json!({"ok": true, "targets": targets}))
}

async fn api_sync_set(State(st): State<Arc<AppState>>, Json(req): Json<SyncSetReq>) -> Json<Value> {
    let clean: Vec<u16> = req
        .targets
        .into_iter()
        .filter(|&x| x != req.idx && x > 0)
        .collect();
    st.sync_map.write().await.insert(req.idx, clean.clone());
    Json(json!({"ok": true, "targets": clean}))
}

async fn api_sync_tap(State(st): State<Arc<AppState>>, Json(req): Json<SyncTapReq>) -> Json<Value> {
    let targets = st
        .sync_map
        .read()
        .await
        .get(&req.idx)
        .cloned()
        .unwrap_or_default();
    if targets.is_empty() {
        return Json(json!({"ok": true, "count": 0}));
    }
    let mut handles = Vec::new();
    for t in targets {
        let cdp = st.cdp.clone();
        let (fx, fy) = (req.fx, req.fy);
        handles.push(tokio::spawn(async move {
            cdp.tap_ratio(19200 + t, fx, fy).await.is_ok()
        }));
    }
    let mut ok_cnt = 0usize;
    for h in handles {
        if matches!(h.await, Ok(true)) {
            ok_cnt += 1;
        }
    }
    Json(json!({"ok": true, "count": ok_cnt}))
}

async fn api_sync_swipe(
    State(st): State<Arc<AppState>>,
    Json(req): Json<SyncSwipeReq>,
) -> Json<Value> {
    let targets = st
        .sync_map
        .read()
        .await
        .get(&req.idx)
        .cloned()
        .unwrap_or_default();
    if targets.is_empty() {
        return Json(json!({"ok": true, "count": 0}));
    }
    let mut handles = Vec::new();
    for t in targets {
        let cdp = st.cdp.clone();
        let (fx1, fy1, fx2, fy2) = (req.fx1, req.fy1, req.fx2, req.fy2);
        handles.push(tokio::spawn(async move {
            cdp.swipe_ratio(19200 + t, fx1, fy1, fx2, fy2).await.is_ok()
        }));
    }
    let mut ok_cnt = 0usize;
    for h in handles {
        if matches!(h.await, Ok(true)) {
            ok_cnt += 1;
        }
    }
    Json(json!({"ok": true, "count": ok_cnt}))
}

async fn index_page() -> Html<&'static str> {
    Html(UI_HTML)
}

async fn api_overview(State(st): State<Arc<AppState>>) -> Json<Value> {
    let wans = st.wans.read().await.clone();
    let mgr_arc = st.mgr.clone();
    let instances = tokio::task::spawn_blocking(move || {
        let guard = mgr_arc.blocking_read();
        guard.list_status()
    })
    .await
    .unwrap_or_default();

    let running_count = instances.iter().filter(|x| x.running).count();
    let total_ram_mb: f64 = instances.iter().map(|x| x.ram_mb).sum();
    let (settings, has_chromium, presets) = {
        let g = st.mgr.read().await;
        (
            g.settings.clone(),
            g.has_bundled_chromium(),
            g.load_presets(),
        )
    };
    let hardware = st.hardware.read().await.clone();
    let cache_stats = st.asset_cache.stats();
    let worker_count = st.workers.active_count().await;
    let ld_playing = st.ldrec.status_map().await;
    let ld_paused = st.ldrec.paused_map().await;
    let live_recording = st.ldrec.live_recording_ids().await;
    let sync_map_snap = st.sync_map.read().await.clone();
    Json(json!({
        "wans": wans,
        "instances": instances,
        "running_count": running_count,
        "total_ram_mb": (total_ram_mb * 10.0).round() / 10.0,
        "settings": settings,
        "has_chromium": has_chromium,
        "hardware": hardware,
        "presets": presets,
        "cache_stats": cache_stats,
        "worker_count": worker_count,
        "ld_playing": ld_playing,
        "ld_paused": ld_paused,
        "live_recording": live_recording,
        "sync_map": sync_map_snap
    }))
}

#[derive(Deserialize)]
struct PresetSaveReq {
    name: String,
    #[serde(default)]
    desc: String,
}

#[derive(Deserialize)]
struct PresetNameReq {
    name: String,
}

#[derive(Deserialize)]
struct PresetBuiltinReq {
    preset_id: String,
    igpu_ratio: Option<u8>,
}

#[derive(Deserialize)]
struct PresetImportReq {
    preset_json: String,
    #[serde(default)]
    apply_now: bool,
}

async fn api_hardware_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    let hw = tokio::task::spawn_blocking(winapi::detect_hardware_profile)
        .await
        .unwrap_or_else(|_| winapi::detect_hardware_profile());
    *st.hardware.write().await = hw.clone();
    Json(json!({"ok": true, "hardware": hw}))
}

async fn api_presets_list(State(st): State<Arc<AppState>>) -> Json<Value> {
    let presets = st.mgr.read().await.load_presets();
    let hardware = st.hardware.read().await.clone();
    Json(json!({"ok": true, "presets": presets, "hardware": hardware}))
}

async fn api_preset_save(
    State(st): State<Arc<AppState>>,
    Json(req): Json<PresetSaveReq>,
) -> Json<Value> {
    let g = st.mgr.read().await;
    match g.save_current_as_preset(&req.name, &req.desc) {
        Ok(p) => {
            let list = g.load_presets();
            Json(json!({"ok": true, "preset": p, "presets": list}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_preset_apply(
    State(st): State<Arc<AppState>>,
    Json(req): Json<PresetNameReq>,
) -> Json<Value> {
    let res = {
        let mut g = st.mgr.write().await;
        let r = g.apply_saved_preset(&req.name);
        let s = g.settings.clone();
        (r, s)
    };
    match res.0 {
        Ok((msg, fps_updates)) => {
            st.cdp.set_block_trackers(res.1.block_trackers);
            let cdp = st.cdp.clone();
            tokio::spawn(async move {
                for (idx, fps) in fps_updates {
                    let port = 19200 + idx;
                    if BrowserManager::is_cdp_alive_async(port).await {
                        let _ = cdp.set_fps(port, fps).await;
                    }
                }
            });
            Json(json!({"ok": true, "msg": msg, "settings": res.1}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_preset_apply_builtin(
    State(st): State<Arc<AppState>>,
    Json(req): Json<PresetBuiltinReq>,
) -> Json<Value> {
    let hw = st.hardware.read().await.clone();
    let res = {
        let mut g = st.mgr.write().await;
        let r = g.apply_builtin_preset(&req.preset_id, &hw, req.igpu_ratio);
        let s = g.settings.clone();
        (r, s)
    };
    match res.0 {
        Ok((msg, fps_updates)) => {
            st.cdp.set_block_trackers(res.1.block_trackers);
            let cdp = st.cdp.clone();
            tokio::spawn(async move {
                for (idx, fps) in fps_updates {
                    let port = 19200 + idx;
                    if BrowserManager::is_cdp_alive_async(port).await {
                        let _ = cdp.set_fps(port, fps).await;
                    }
                }
            });
            Json(json!({"ok": true, "msg": msg, "settings": res.1}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_preset_delete(
    State(st): State<Arc<AppState>>,
    Json(req): Json<PresetNameReq>,
) -> Json<Value> {
    let g = st.mgr.read().await;
    match g.delete_preset(&req.name) {
        Ok(removed) => {
            let list = g.load_presets();
            Json(json!({"ok": true, "removed": removed, "presets": list}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_preset_import(
    State(st): State<Arc<AppState>>,
    Json(req): Json<PresetImportReq>,
) -> Json<Value> {
    let imported = {
        let g = st.mgr.read().await;
        g.import_preset_json(&req.preset_json)
    };
    match imported {
        Ok(p) => {
            let mut msg = format!("📥 已匯入方案「{}」", p.name);
            if req.apply_now {
                let res = {
                    let mut g = st.mgr.write().await;
                    let r = g.apply_saved_preset(&p.name);
                    let bt = g.settings.block_trackers;
                    (r, bt)
                };
                if let Ok((m, fps_updates)) = res.0 {
                    msg = m;
                    st.cdp.set_block_trackers(res.1);
                    let cdp = st.cdp.clone();
                    tokio::spawn(async move {
                        for (idx, fps) in fps_updates {
                            let port = 19200 + idx;
                            if BrowserManager::is_cdp_alive_async(port).await {
                                let _ = cdp.set_fps(port, fps).await;
                            }
                        }
                    });
                }
            }
            let list = st.mgr.read().await.load_presets();
            Json(json!({"ok": true, "msg": msg, "preset": p, "presets": list}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_cache_stats(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(st.asset_cache.stats())
}

async fn api_cache_prune(State(st): State<Arc<AppState>>) -> Json<Value> {
    let removed = st.asset_cache.prune_if_needed().await;
    Json(json!({"ok": true, "removed": removed, "stats": st.asset_cache.stats()}))
}

async fn api_cache_clear(State(st): State<Arc<AppState>>) -> Json<Value> {
    let removed = st.asset_cache.clear_all().await;
    Json(json!({"ok": true, "removed": removed, "stats": st.asset_cache.stats()}))
}

/// 🛑 全域緊急停止（一鍵停全體自動化腳本＋批次排隊＋全部 .record 無限循環＋全部原生錄製＋清空全體同步＋自動解鎖卡死手指！）
async fn api_panic_stop(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.batch_pause.store(false, Ordering::SeqCst);
    {
        let cancel = st.batch_cancel.read().await.clone();
        cancel.store(true, Ordering::SeqCst);
    }
    let stopped_scripts = st.scripts.stop_all().await;
    let stopped_ld_ids = st.ldrec.stop_all().await;
    let stopped_rec = st.ldrec.live_rec_stop_all().await;
    st.h264.stop_all().await;
    st.screencast.stop_all().await;
    st.cdp.restore_all_hd_windows().await;
    let cleared_sync = {
        let mut m = st.sync_map.write().await;
        let n = m.len();
        m.clear();
        n
    };
    let mut unlock_ids: std::collections::HashSet<u16> = std::collections::HashSet::new();
    for id in stopped_scripts {
        unlock_ids.insert(id);
    }
    for id in &stopped_ld_ids {
        unlock_ids.insert(*id);
    }
    for idx in unlock_ids {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            cdp.release_stuck_touch(19200 + idx).await;
        });
    }
    Json(json!({
        "ok": true,
        "stopped_ld": stopped_ld_ids.len(),
        "stopped_rec": stopped_rec,
        "cleared_sync": cleared_sync
    }))
}

async fn api_ldrecord_prefs_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    let p = st.base_dir.join("fufu_record_prefs.json");
    let v: Value = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    Json(json!({"ok": true, "prefs": v}))
}

async fn api_ldrecord_prefs_set(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let _guard = st.accounts_lock.lock().await;
    let p = st.base_dir.join("fufu_record_prefs.json");
    let mut cur: serde_json::Map<String, Value> = std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .and_then(|v: Value| v.as_object().cloned())
        .unwrap_or_default();
    if let Some(obj) = body.get("prefs").and_then(Value::as_object) {
        for (k, v) in obj {
            cur.insert(k.clone(), v.clone());
        }
    } else if let (Some(fname), Some(cfg)) = (
        body.get("file_name").and_then(Value::as_str),
        body.get("cfg"),
    ) {
        cur.insert(fname.to_string(), cfg.clone());
    }
    if let Ok(txt) = serde_json::to_string_pretty(&Value::Object(cur.clone())) {
        let _ = winapi::atomic_write(&p, txt.as_bytes());
    }
    Json(json!({"ok": true, "prefs": Value::Object(cur)}))
}

async fn api_refresh_wans(State(st): State<Arc<AppState>>) -> Json<Value> {
    proxy::refresh_wan_external_ips(st.wans.clone()).await;
    let wans = st.wans.read().await.clone();
    Json(json!({"ok": true, "wans": wans}))
}

async fn api_launch(State(st): State<Arc<AppState>>, Json(req): Json<IdsReq>) -> Json<Value> {
    let interval_ms = st
        .mgr
        .read()
        .await
        .settings
        .batch_interval_ms
        .clamp(200, 30000);
    let mut results = Vec::new();
    for (pos, idx) in req.ids.iter().copied().enumerate() {
        // P1-8 序列化同多撥池啟動：取得該台對應 WAN 專屬鎖，防止並發啟動撞上同一 pool_ipX SingletonLock！
        let wan_key = st
            .mgr
            .read()
            .await
            .configs
            .get(&idx)
            .map(|c| c.wan)
            .unwrap_or(0);
        let wan_lock = {
            let mut locks = st.pool_launch_locks.lock().await;
            locks
                .entry(wan_key)
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _wan_guard = wan_lock.lock().await;

        let mgr_arc = st.mgr.clone();
        let res = tokio::task::spawn_blocking(move || {
            let guard = mgr_arc.blocking_read();
            guard.launch_instance(idx, pos)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match res {
            Ok(outcome) => {
                if let Some(pid) = outcome.pid {
                    st.mgr.write().await.launched_pids.insert(idx, pid);
                }
                let mut vcdp_err: Option<String> = None;
                if let Some(pool_port) = outcome.pool_port {
                    // 🧬 階段 2-4：立即為這台綁定虛擬 CDP 埠 (19200+idx) -> 導向真實池埠 (19900+wan)！
                    if let Err(e) = st.vcdp.ensure_virtual_port(idx, pool_port).await {
                        vcdp_err = Some(e);
                    }
                }
                if let Some(e) = vcdp_err {
                    results.push(json!({"idx": idx, "ok": false, "err": e}));
                    continue;
                }
                // 啟動後立即排程極速附加 CDP Worker（共用快取＋純淨無擴充注入），不等 3 秒輪詢！
                let st_wk = st.clone();
                let pool_p_opt = outcome.pool_port;
                tokio::spawn(async move {
                    let probe_port = pool_p_opt.unwrap_or(19200 + idx);
                    for _ in 0..12 {
                        sleep(Duration::from_millis(350)).await;
                        if BrowserManager::is_cdp_alive_async(probe_port).await
                            && BrowserManager::is_cdp_alive_async(19200 + idx).await
                        {
                            let (enable_cache, enable_zero_ext, layout_mode, wan, fps) = {
                                let g = st_wk.mgr.read().await;
                                let c = g.configs.get(&idx);
                                (
                                    g.settings.shared_cache,
                                    (g.settings.use_chromium || g.settings.shared_gpu_pool)
                                        && g.has_bundled_chromium(),
                                    g.settings.layout_mode.clone(),
                                    c.map(|x| x.wan).unwrap_or(1),
                                    c.map(|x| x.fps).unwrap_or(10),
                                )
                            };
                            if enable_cache || enable_zero_ext {
                                st_wk
                                    .workers
                                    .ensure_worker(WorkerRuntimeConfig {
                                        idx,
                                        wan,
                                        fps,
                                        layout_mode,
                                        enable_cache,
                                        enable_zero_ext,
                                        web_port: WEB_PORT,
                                    })
                                    .await;
                            }
                            break;
                        }
                    }
                });
                results.push(json!({"idx": idx, "ok": true, "msg": outcome.msg}));
            }
            Err(err) => results.push(json!({"idx": idx, "ok": false, "err": err})),
        }
        if req.ids.len() > 1 && pos + 1 < req.ids.len() {
            sleep(Duration::from_millis(interval_ms)).await;
        }
    }
    sleep(Duration::from_millis(800)).await;
    let mgr_arc = st.mgr.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let guard = mgr_arc.blocking_read();
        guard.sync_manifest_poc();
        if guard.settings.group_taskbar {
            let _ = guard.group_taskbar_windows();
        }
    })
    .await;
    Json(json!({"ok": true, "results": results}))
}

async fn api_stop(State(st): State<Arc<AppState>>, Json(req): Json<IdsReq>) -> Json<Value> {
    let mut standalone_ids = Vec::new();
    for &idx in &req.ids {
        st.workers.stop_worker(idx).await;
        st.cdp.drop_port(19200 + idx).await;
        // 🧬 分組共享 GPU 池模式：透過 Target.closeTarget 優雅只關本台分頁，絕不連坐同池其他 4 台！
        if st.vcdp.close_pooled_instance(idx).await {
            continue;
        }
        // P0-2 雙重防連坐：即使重啟核心後 vcdp.slots 無紀錄，只要對應池埠活著就走池埠只關本台，絕不掉進 kill_process_tree！
        let wan = st.mgr.read().await.configs.get(&idx).map(|c| c.wan).unwrap_or(0);
        if wan > 0 {
            let pool_port = 19900 + wan;
            if BrowserManager::is_cdp_alive_async(pool_port).await
                && VirtualCdpHub::close_target_by_pool(pool_port, idx).await
            {
                continue;
            }
        }
        standalone_ids.push(idx);
    }
    let mgr_arc = st.mgr.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let guard = mgr_arc.blocking_read();
        for idx in &standalone_ids {
            let _ = guard.stop_instance(*idx);
        }
        guard.sync_manifest_poc();
    })
    .await;
    {
        let mut guard = st.mgr.write().await;
        for idx in &req.ids {
            guard.launched_pids.remove(idx);
        }
    }
    Json(json!({"ok": true}))
}

async fn api_config_update(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ConfigUpdateReq>,
) -> Json<Value> {
    let mut guard = st.mgr.write().await;
    if let Some(cfg) = guard.configs.get_mut(&req.idx) {
        if let Some(n) = req.note {
            cfg.note = n;
        }
        if let Some(w) = req.wan {
            cfg.wan = w;
        }
        if let Some(p) = req.custom_proxy {
            cfg.custom_proxy = p;
        }
        if let Some(f) = req.fps {
            cfg.fps = f.clamp(1, 60);
        }
        if let Some(d) = req.low_dpr {
            cfg.low_dpr = d;
        }
        if let Some(ig) = req.use_igpu {
            cfg.use_igpu = ig;
        }
        if let Some(u) = req.url {
            cfg.url = u.trim().to_string();
        }
        let new_fps = cfg.fps;
        guard.save_config();
        drop(guard);

        if BrowserManager::is_cdp_alive_async(19200 + req.idx).await {
            let _ = st.cdp.set_fps(19200 + req.idx, new_fps).await;
        }
        Json(json!({"ok": true}))
    } else {
        Json(json!({"ok": false, "err": "找不到台號"}))
    }
}

async fn api_add_instance(State(st): State<Arc<AppState>>, Json(req): Json<AddReq>) -> Json<Value> {
    let mut guard = st.mgr.write().await;
    let idx = req.idx;
    if idx == 0 || idx > 500 {
        return Json(json!({"ok": false, "err": "台號須在 1~500 之間"}));
    }
    guard.configs.insert(
        idx,
        InstanceConfig {
            idx,
            note: req.note.unwrap_or_else(|| format!("實例 #{:03}", idx)),
            ld_ip: "直連".to_string(),
            wan: req.wan.unwrap_or(0),
            custom_proxy: req.custom_proxy.unwrap_or_default(),
            fps: 15,
            low_dpr: false,
            use_igpu: false,
            url: req.url.unwrap_or_default().trim().to_string(),
        },
    );
    guard.save_config();
    Json(json!({"ok": true}))
}

async fn api_set_fps_batch(
    State(st): State<Arc<AppState>>,
    Json(req): Json<FpsBatchReq>,
) -> Json<Value> {
    let fps = req.fps.clamp(1, 60);
    {
        let mut guard = st.mgr.write().await;
        for idx in &req.ids {
            if let Some(c) = guard.configs.get_mut(idx) {
                c.fps = fps;
            }
        }
        guard.save_config();
    }
    for idx in req.ids {
        let port = 19200 + idx;
        if BrowserManager::is_cdp_alive_async(port).await {
            let _ = st.cdp.set_fps(port, fps).await;
        }
    }
    Json(json!({"ok": true, "fps": fps}))
}

async fn api_set_low_dpr_batch(
    State(st): State<Arc<AppState>>,
    Json(req): Json<LowDprBatchReq>,
) -> Json<Value> {
    let mut updated = 0usize;
    {
        let mut guard = st.mgr.write().await;
        for idx in &req.ids {
            if let Some(c) = guard.configs.get_mut(idx) {
                c.low_dpr = req.low_dpr;
                updated += 1;
            }
        }
        guard.save_config();
    }
    Json(json!({"ok": true, "count": updated, "low_dpr": req.low_dpr}))
}

async fn api_set_igpu_batch(
    State(st): State<Arc<AppState>>,
    Json(req): Json<IgpuBatchReq>,
) -> Json<Value> {
    let mut updated = 0usize;
    {
        let mut guard = st.mgr.write().await;
        for idx in &req.ids {
            if let Some(c) = guard.configs.get_mut(idx) {
                c.use_igpu = req.use_igpu;
                updated += 1;
            }
        }
        guard.save_config();
    }
    Json(json!({"ok": true, "count": updated, "use_igpu": req.use_igpu}))
}

async fn api_front(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    let idx = req.idx;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = mgr_arc.blocking_read().bring_to_front(idx);
    })
    .await;
    Json(json!({"ok": true}))
}

async fn api_tile(State(st): State<Arc<AppState>>, Json(req): Json<TileReq>) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    let default_cols = st.mgr.read().await.settings.tile_cols;
    let cols = req.cols.unwrap_or(default_cols);
    let auto_fit = req.auto_fit.unwrap_or(true);
    let n = tokio::task::spawn_blocking(move || {
        mgr_arc.blocking_read().tile_windows(cols, auto_fit).unwrap_or(0)
    })
    .await
    .unwrap_or(0);
    Json(json!({"ok": true, "count": n}))
}

async fn api_settings_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    let s = st.mgr.read().await.settings.clone();
    Json(serde_json::to_value(s).unwrap_or(json!({})))
}

async fn api_settings_set(
    State(st): State<Arc<AppState>>,
    Json(req): Json<SettingsPatchReq>,
) -> Json<Value> {
    let mut guard = st.mgr.write().await;
    if let Some(v) = req.mute_audio {
        guard.settings.mute_audio = v;
    }
    if let Some(v) = req.batch_interval_ms {
        guard.settings.batch_interval_ms = v.clamp(200, 30000);
    }
    if let Some(v) = req.win_preset {
        guard.settings.win_preset = v;
    }
    if let Some(v) = req.tile_cols {
        guard.settings.tile_cols = v.clamp(1, 12);
    }
    if let Some(v) = req.max_concurrent_scripts {
        guard.settings.max_concurrent_scripts = v.clamp(1, 35);
    }
    if let Some(v) = req.watchdog_enabled {
        guard.settings.watchdog_enabled = v;
    }
    if let Some(v) = req.layout_mode {
        guard.settings.layout_mode = if v == "full" {
            "full".to_string()
        } else {
            "ld_1to1".to_string()
        };
    }
    if let Some(v) = req.sync_groups {
        guard.settings.sync_groups = v;
    }
    if let Some(v) = req.listen_lan {
        guard.settings.listen_lan = v;
    }
    if let Some(v) = req.block_trackers {
        guard.settings.block_trackers = v;
        st.cdp.set_block_trackers(v);
    }
    let mut trigger_group = false;
    if let Some(v) = req.group_taskbar {
        guard.settings.group_taskbar = v;
        if v {
            trigger_group = true;
        }
    }
    if let Some(v) = req.auto_bg_fps {
        guard.settings.auto_bg_fps = v;
    }
    if let Some(v) = req.bg_fps {
        guard.settings.bg_fps = v.clamp(1, 10);
    }
    if let Some(v) = req.shared_cache {
        guard.settings.shared_cache = v;
    }
    if let Some(v) = req.use_chromium {
        if v && !guard.has_bundled_chromium() {
            return Json(json!({
                "ok": false,
                "error": "尚未在 bin\\chromium\\chrome.exe 找到純淨 Chromium 核心！（請執行 scripts\\setup_bins.ps1 安裝）"
            }));
        }
        guard.settings.use_chromium = v;
        if !v {
            guard.settings.shared_gpu_pool = false;
        }
    }
    if let Some(v) = req.shared_gpu_pool {
        if v && !guard.has_bundled_chromium() {
            return Json(json!({
                "ok": false,
                "error": "尚未安裝純淨 Chromium，無法啟用共享 GPU 池！"
            }));
        }
        guard.settings.shared_gpu_pool = v;
        if v {
            guard.settings.use_chromium = true;
        }
    }
    guard.save_settings();
    let saved = guard.settings.clone();
    drop(guard);
    if trigger_group {
        let mgr_arc = st.mgr.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = mgr_arc.blocking_read().group_taskbar_windows();
        })
        .await;
    }
    Json(json!({"ok": true, "settings": saved}))
}

async fn api_windows_save(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    match tokio::task::spawn_blocking(move || mgr_arc.blocking_read().save_window_positions()).await
    {
        Ok(Ok(n)) => Json(json!({"ok": true, "count": n})),
        Ok(Err(e)) => Json(json!({"ok": false, "error": e})),
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

async fn api_windows_restore(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    match tokio::task::spawn_blocking(move || mgr_arc.blocking_read().restore_window_positions())
        .await
    {
        Ok(Ok(n)) => Json(json!({"ok": true, "count": n})),
        Ok(Err(e)) => Json(json!({"ok": false, "error": e})),
        Err(e) => Json(json!({"ok": false, "error": e.to_string()})),
    }
}

async fn api_windows_visibility(
    State(st): State<Arc<AppState>>,
    Json(req): Json<WinVisReq>,
) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    let show = req.show;
    let n = tokio::task::spawn_blocking(move || {
        mgr_arc
            .blocking_read()
            .set_all_windows_visible(show)
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0);
    Json(json!({"ok": true, "count": n, "show": show}))
}

async fn api_windows_group_taskbar(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    let n = tokio::task::spawn_blocking(move || mgr_arc.blocking_read().group_taskbar_windows())
        .await
        .unwrap_or(0);
    Json(json!({"ok": true, "count": n}))
}

async fn api_ldrecords_list(State(st): State<Arc<AppState>>) -> Json<Value> {
    let records = LdRecordPlayer::list_records();
    let playing = st.ldrec.status_map().await;
    let paused = st.ldrec.paused_map().await;
    Json(json!({"records": records, "playing": playing, "paused": paused}))
}

async fn api_ldrecord_play(
    State(st): State<Arc<AppState>>,
    Json(req): Json<LdRecPlayReq>,
) -> Json<Value> {
    let loop_mode = req.loop_mode.unwrap_or_else(|| "count".to_string());
    let loops = req.loops.unwrap_or(1);
    let duration_min = req.duration_min.unwrap_or(10);
    let loop_interval_ms = req.loop_interval_ms.unwrap_or(0);
    let speed = req.speed.unwrap_or(1.0);
    let is_ld_1to1 = st.mgr.read().await.settings.layout_mode == "ld_1to1";
    let top_bar_pct = if is_ld_1to1 {
        0.0
    } else {
        match req.top_bar_pct {
            Some(v) => v,
            None => {
                if req.strip_chrome_bar.unwrap_or(true) {
                    0.125
                } else {
                    0.0
                }
            }
        }
    };
    let offset_x_pct = req.offset_x_pct.unwrap_or(0.0);
    let offset_y_pct = req.offset_y_pct.unwrap_or(0.0);
    let aspect_fit = if is_ld_1to1 {
        false
    } else {
        req.aspect_fit.unwrap_or(true)
    };
    let show_dot = req.show_dot.unwrap_or(true);
    let swipe_scale = req.swipe_scale.unwrap_or(1.0).clamp(0.5, 2.5);
    let transcribe = req.transcribe.unwrap_or(false);
    let rec_opt = if transcribe {
        Some(st.rec.clone())
    } else {
        None
    };

    let mut results = Vec::new();
    for idx in req.ids {
        let opts = PlayOptions {
            file_name: req.file_name.clone(),
            loop_mode: loop_mode.clone(),
            loops,
            duration_min,
            loop_interval_ms,
            speed,
            swipe_scale,
            top_bar_pct,
            offset_x_pct,
            offset_y_pct,
            aspect_fit,
            show_dot,
        };
        match st
            .ldrec
            .play(st.cdp.clone(), rec_opt.clone(), idx, opts)
            .await
        {
            Ok(cnt) => results.push(json!({"idx": idx, "ok": true, "actions": cnt, "transcribe": transcribe})),
            Err(e) => results.push(json!({"idx": idx, "ok": false, "error": e})),
        }
    }
    Json(json!({"ok": true, "results": results}))
}

async fn api_ldrecord_stop(State(st): State<Arc<AppState>>, Json(req): Json<IdsReq>) -> Json<Value> {
    let mut stopped_ids = Vec::new();
    for idx in req.ids {
        if st.ldrec.stop(idx).await {
            stopped_ids.push(idx);
        }
    }
    for idx in stopped_ids {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            cdp.release_stuck_touch(19200 + idx).await;
        });
    }
    Json(json!({"ok": true}))
}

async fn api_ldrecord_rec_start(
    State(st): State<Arc<AppState>>,
    Json(req): Json<IdReq>,
) -> Json<Value> {
    st.ldrec.live_rec_start(req.idx).await;
    Json(json!({"ok": true}))
}

async fn api_ldrecord_rec_stop(
    State(st): State<Arc<AppState>>,
    Json(req): Json<LdRecStopSaveReq>,
) -> Json<Value> {
    match st
        .ldrec
        .live_rec_stop_and_save(req.idx, req.name.as_deref())
        .await
    {
        Ok(Some((file_name, actions, duration_ms))) => Json(json!({
            "ok": true,
            "saved": true,
            "file_name": file_name,
            "actions": actions,
            "duration_ms": duration_ms
        })),
        Ok(None) => Json(json!({"ok": true, "saved": false})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_ldrecord_rec_state(
    State(st): State<Arc<AppState>>,
    Path(idx): Path<u16>,
) -> Json<Value> {
    let s = st.ldrec.live_rec_state(idx).await;
    Json(json!(s))
}

async fn api_ldrecord_merge(Json(req): Json<LdRecMergeReq>) -> Json<Value> {
    match LdRecordPlayer::merge_records(&req.items, &req.out_name) {
        Ok((file_name, ops, duration_ms)) => Json(json!({
            "ok": true,
            "file_name": file_name,
            "operations": ops,
            "duration_ms": duration_ms
        })),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_ldrecord_rename(Json(req): Json<LdRecRenameReq>) -> Json<Value> {
    match LdRecordPlayer::rename_record(&req.old_name, &req.new_name) {
        Ok(file_name) => Json(json!({"ok": true, "file_name": file_name})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_ldrecord_duplicate(Json(req): Json<LdRecFileReq>) -> Json<Value> {
    match LdRecordPlayer::duplicate_record(&req.file_name, req.new_name.as_deref()) {
        Ok(file_name) => Json(json!({"ok": true, "file_name": file_name})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_ldrecord_delete(Json(req): Json<LdRecFileReq>) -> Json<Value> {
    match LdRecordPlayer::delete_record(&req.file_name) {
        Ok(()) => Json(json!({"ok": true})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_ldrecord_open_dir(Json(req): Json<LdRecOpenDirReq>) -> Json<Value> {
    let dir = if req.which == "ld" {
        ld_records_dir().unwrap_or_else(fufu_records_dir)
    } else {
        let d = fufu_records_dir();
        let _ = std::fs::create_dir_all(&d);
        d
    };
    let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
    Json(json!({"ok": true, "dir": dir.to_string_lossy()}))
}

/// 併發排隊批次跑自動化腳本教本（具備 batch_cancel 取消旗標，按「全部停止」立即中止排隊絕不再補下一台！）
async fn api_script_batch(
    State(st): State<Arc<AppState>>,
    Json(req): Json<BatchScriptReq>,
) -> Json<Value> {
    let mgr_arc = st.mgr.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = mgr_arc.blocking_read().list_status();
    })
    .await;

    let def_conc = st.mgr.read().await.settings.max_concurrent_scripts;
    let max_conc = req.max_concurrent.unwrap_or(def_conc).clamp(1, 35);
    let sem = Arc::new(Semaphore::new(max_conc));
    let total = req.ids.len();
    st.batch_pause.store(false, Ordering::SeqCst);

    // 建立全新取消旗標並先取消前一次未完成的排隊
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = st.batch_cancel.write().await;
        guard.store(true, Ordering::SeqCst);
        *guard = cancel.clone();
    }

    let st_bg = st.clone();
    tokio::spawn(async move {
        'queue: for idx in req.ids {
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            // 批次被暫停時，連「還沒開跑」的台也要停住，不能讓佇列偷偷補上。
            let permit = loop {
                if cancel.load(Ordering::SeqCst) {
                    break 'queue;
                }
                if st_bg.batch_pause.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(400)).await;
                    continue;
                }
                let p = match sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break 'queue,
                };
                if cancel.load(Ordering::SeqCst) {
                    drop(p);
                    break 'queue;
                }
                if st_bg.batch_pause.load(Ordering::SeqCst) {
                    // 等許可證時剛好被按暫停：先還回去，繼續等續跑。
                    drop(p);
                    continue;
                }
                break p;
            };
            let st_one = st_bg.clone();
            let sid = req.script_id;
            let params = req.params.clone();
            let c_one = cancel.clone();
            tokio::spawn(async move {
                let _ = st_one.scripts.run_script(idx, sid, params, false).await;
                loop {
                    sleep(Duration::from_secs(2)).await;
                    if c_one.load(Ordering::SeqCst) {
                        break;
                    }
                    let log = st_one.scripts.get_log(idx).await;
                    let still_running = log
                        .get("running")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let paused = log.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
                    // 暫停的台不再佔用批次併發名額，否則後面排隊的 30 台會被一顆暫停鈕永久卡住。
                    if !still_running || paused {
                        break;
                    }
                }
                drop(permit);
            });
            sleep(Duration::from_millis(350)).await;
        }
    });

    Json(json!({"ok": true, "queued": total, "max_concurrent": max_conc}))
}

async fn api_script_batch_pause(
    State(st): State<Arc<AppState>>,
    Json(req): Json<BatchPauseReq>,
) -> Json<Value> {
    st.batch_pause.store(req.paused, Ordering::SeqCst);
    Json(json!({"ok": true, "paused": req.paused}))
}

async fn api_script_stop_all(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.batch_pause.store(false, Ordering::SeqCst);
    // 1. 先立即設取消旗標，防止批次排隊補發下一台！
    {
        let cancel = st.batch_cancel.read().await.clone();
        cancel.store(true, Ordering::SeqCst);
    }
    // 2. 一次終止全部正在跑的教本進程樹，並逐台並發解鎖殘留手指！
    let stopped = st.scripts.stop_all().await;
    for idx in stopped {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            cdp.release_stuck_touch(19200 + idx).await;
        });
    }
    Json(json!({"ok": true}))
}

async fn api_shot(
    State(st): State<Arc<AppState>>,
    Path(idx): Path<u16>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    st.recent_viewed.write().await.insert(idx, Instant::now());
    let quality: u8 = q
        .get("q")
        .and_then(|s| s.parse().ok())
        .unwrap_or(65)
        .clamp(20, 95);
    match st.frames.get_frame(&st.cdp, idx, quality).await {
        Ok((bytes, game_ratio)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    header::HeaderName::from_static("x-fufu-game-ratio"),
                    HeaderValue::from_str(&format!("{:.5}", game_ratio))
                        .unwrap_or_else(|_| HeaderValue::from_static("0.88043")),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

// ====== 🔗 類 OSLink 單台授權分享連結 ＋ Cloudflare 外網通道 API ======

/// 判斷本次請求是否由 HTTPS 反向代理（Cloudflare Tunnel 等）進來，用於自動加 `Secure` cookie。
fn is_https_request(headers: &axum::http::HeaderMap) -> bool {
    let forwarded = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("https")
        })
        .unwrap_or(false);
    let cf_visitor = headers
        .get("cf-visitor")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("\"scheme\":\"https\""))
        .unwrap_or(false);
    forwarded || cf_visitor
}

fn client_ip_from(addr: SocketAddr, headers: &axum::http::HeaderMap) -> IpAddr {
    if addr.ip().is_loopback() {
        headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
            .unwrap_or_else(|| addr.ip())
    } else {
        addr.ip()
    }
}

async fn guest_is_rate_limited(st: &AppState, ip: IpAddr) -> bool {
    let mut fails = st.guest_fails.lock().await;
    if let Some((cnt, since)) = fails.get(&ip) {
        if *cnt >= 15 && since.elapsed() < Duration::from_secs(300) {
            return true;
        }
        if since.elapsed() >= Duration::from_secs(300) {
            fails.remove(&ip);
        }
    }
    false
}

async fn guest_record_fail(st: &AppState, ip: IpAddr) {
    let mut fails = st.guest_fails.lock().await;
    if fails.len() >= 4096 {
        fails.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(300));
        if fails.len() >= 4096 {
            fails.clear();
        }
    }
    let entry = fails.entry(ip).or_insert((0, Instant::now()));
    if entry.1.elapsed() >= Duration::from_secs(300) {
        *entry = (1, Instant::now());
    } else {
        entry.0 += 1;
    }
}

fn is_unknown_token_err(msg: &str) -> bool {
    msg.contains("找不到") || msg.contains("不存在")
}

async fn share_guest_page() -> Html<&'static str> {
    Html(SHARE_HTML)
}

#[derive(Deserialize)]
struct ShareCreateReq {
    #[serde(default)]
    label: String,
    allowed_ids: Vec<u16>,
    #[serde(default = "default_share_ctrl")]
    can_control: bool,
    #[serde(default = "default_share_ctrl")]
    can_scripts: bool,
    #[serde(default = "default_share_ctrl")]
    can_sync: bool,
    #[serde(default = "default_passcode_mode")]
    passcode_mode: String,
    #[serde(default)]
    passcode: String,
    #[serde(default = "default_pin_minutes")]
    pin_minutes: u64,
    #[serde(default = "default_share_ttl")]
    ttl_hours: u64,
}
fn default_share_ctrl() -> bool {
    true
}
fn default_passcode_mode() -> String {
    "timed".to_string()
}
fn default_pin_minutes() -> u64 {
    60
}
fn default_share_ttl() -> u64 {
    24
}

#[derive(Deserialize)]
struct ShareUpdateReq {
    token: String,
    label: Option<String>,
    allowed_ids: Option<Vec<u16>>,
    can_control: Option<bool>,
    can_scripts: Option<bool>,
    can_sync: Option<bool>,
    passcode_mode: Option<String>,
    passcode: Option<String>,
}

#[derive(Deserialize)]
struct ShareIssuePinReq {
    token: String,
    #[serde(default = "default_pin_minutes")]
    ttl_minutes: u64,
    #[serde(default)]
    kick_existing: bool,
}

#[derive(Deserialize)]
struct ShareCloseJoinReq {
    token: String,
    #[serde(default)]
    kick_existing: bool,
}

#[derive(Deserialize)]
struct GuestUnlockReq {
    passcode: String,
}

fn cookie_hdr_str(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
}

fn unauth_room_resp() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"ok": false, "need_passcode": true, "error": "請先輸入小房間密碼解鎖"})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ShareTokenReq {
    token: String,
}

#[derive(Deserialize)]
struct TunnelUrlReq {
    url: String,
}

async fn api_shares_list(State(st): State<Arc<AppState>>) -> Json<Value> {
    let shares = st.shares.list_views().await;
    let tunnel = st.tunnel.status().await;
    Json(json!({"ok": true, "shares": shares, "tunnel": tunnel}))
}

async fn api_shares_create(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ShareCreateReq>,
) -> Json<Value> {
    match st
        .shares
        .create(
            req.label,
            req.allowed_ids,
            req.can_control,
            req.can_scripts,
            req.can_sync,
            req.passcode_mode,
            req.passcode,
            req.pin_minutes,
            req.ttl_hours,
        )
        .await
    {
        Ok((link, issued_pin)) => {
            let shares = st.shares.list_views().await;
            let tunnel = st.tunnel.status().await;
            Json(json!({
                "ok": true,
                "link": link,
                "issued_pin": issued_pin,
                "shares": shares,
                "tunnel": tunnel
            }))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_shares_update(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ShareUpdateReq>,
) -> Json<Value> {
    match st
        .shares
        .update(
            &req.token,
            req.label,
            req.allowed_ids,
            req.can_control,
            req.can_scripts,
            req.can_sync,
            req.passcode_mode,
            req.passcode,
        )
        .await
    {
        Ok(link) => {
            let shares = st.shares.list_views().await;
            let tunnel = st.tunnel.status().await;
            Json(json!({"ok": true, "link": link, "shares": shares, "tunnel": tunnel}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_shares_issue_pin(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ShareIssuePinReq>,
) -> Json<Value> {
    match st
        .shares
        .issue_timed_pin(&req.token, req.ttl_minutes, req.kick_existing)
        .await
    {
        Ok((pin, expires_at, link)) => {
            let shares = st.shares.list_views().await;
            Json(json!({
                "ok": true,
                "pin": pin,
                "expires_at": expires_at,
                "link": link,
                "shares": shares
            }))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_shares_close_join(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ShareCloseJoinReq>,
) -> Json<Value> {
    match st
        .shares
        .close_join_window(&req.token, req.kick_existing)
        .await
    {
        Ok(_link) => {
            let shares = st.shares.list_views().await;
            Json(json!({"ok": true, "shares": shares}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_shares_revoke(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ShareTokenReq>,
) -> Json<Value> {
    match st.shares.revoke(&req.token).await {
        Ok(changed) => {
            let shares = st.shares.list_views().await;
            Json(json!({"ok": true, "changed": changed, "shares": shares}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_shares_delete(
    State(st): State<Arc<AppState>>,
    Json(req): Json<ShareTokenReq>,
) -> Json<Value> {
    match st.shares.delete(&req.token).await {
        Ok(removed) => {
            let shares = st.shares.list_views().await;
            Json(json!({"ok": true, "removed": removed, "shares": shares}))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_tunnel_status(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"ok": true, "tunnel": st.tunnel.status().await}))
}

async fn api_tunnel_start(State(st): State<Arc<AppState>>) -> Json<Value> {
    match st.tunnel.start(WEB_PORT).await {
        Ok(t) => Json(json!({"ok": true, "tunnel": t})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_tunnel_stop(State(st): State<Arc<AppState>>) -> Json<Value> {
    st.tunnel.stop().await;
    Json(json!({"ok": true, "tunnel": st.tunnel.status().await}))
}

async fn api_tunnel_set_url(
    State(st): State<Arc<AppState>>,
    Json(req): Json<TunnelUrlReq>,
) -> Json<Value> {
    match st.tunnel.set_custom_url(req.url).await {
        Ok(t) => Json(json!({"ok": true, "tunnel": t})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

// --- 訪客端獨立 API（強制驗證 token 白名單 ＋ 房間密碼 Cookie，完全隔離主控台與未授權台號！）---

async fn api_guest_unlock(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<GuestUnlockReq>,
) -> Response {
    let ip = client_ip_from(addr, &headers);
    if guest_is_rate_limited(&st, ip).await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "密碼錯誤次數過多，請 5 分鐘後再試"})),
        )
            .into_response();
    }
    match st
        .shares
        .unlock_with_passcode(&token, &req.passcode, is_https_request(&headers))
        .await
    {
        Ok(set_cookie) => {
            st.guest_fails.lock().await.remove(&ip);
            let mut resp = Json(json!({"ok": true})).into_response();
            if !set_cookie.is_empty() {
                if let Ok(v) = HeaderValue::from_str(&set_cookie) {
                    resp.headers_mut().insert(header::SET_COOKIE, v);
                }
            }
            resp
        }
        Err(msg) => {
            guest_record_fail(&st, ip).await;
            let closed = msg.contains("門已關閉");
            let code = if closed {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::UNAUTHORIZED
            };
            (code, Json(json!({"ok": false, "join_closed": closed, "error": msg}))).into_response()
        }
    }
}

async fn api_guest_info(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
) -> Response {
    let ip = client_ip_from(addr, &headers);
    if guest_is_rate_limited(&st, ip).await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "嘗試次數過多，請稍後再試"})),
        )
            .into_response();
    }
    let link = match st.shares.validate(&token, None, false).await {
        Ok(l) => l,
        Err(msg) => {
            if is_unknown_token_err(&msg) {
                guest_record_fail(&st, ip).await;
            }
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if !link.is_join_window_open(now) {
            return Json(json!({
                "ok": false,
                "join_closed": true,
                "label": link.label,
                "error": "目前未開放新訪客加入（不提供密碼輸入），請向房主索取新的 1 小時限時入場碼！"
            }))
            .into_response();
        }
        return Json(json!({
            "ok": false,
            "need_passcode": true,
            "label": link.label,
            "passcode_mode": link.effective_mode(),
            "pin_expires_at": link.passcode_expires_at
        }))
        .into_response();
    }
    let mut machines = Vec::new();
    let cfg_notes: HashMap<u16, String> = {
        let g = st.mgr.read().await;
        link.allowed_ids
            .iter()
            .map(|&id| {
                let note = g
                    .configs
                    .get(&id)
                    .map(|c| c.note.clone())
                    .unwrap_or_else(|| format!("機台 #{:03}", id));
                (id, note)
            })
            .collect()
    };
    let script_summaries = st.scripts.summaries().await;
    let ld_map = st.ldrec.status_map().await;
    let ld_paused_map = st.ldrec.paused_map().await;
    for &id in &link.allowed_ids {
        let running = BrowserManager::is_cdp_alive_async(19200 + id).await;
        let task = script_summaries.iter().find(|t| t.idx == id && t.running);
        let bot_name = task.map(|t| t.script_name.clone()).unwrap_or_default();
        let bot_paused = task.map(|t| t.paused).unwrap_or(false);
        let ld_name = ld_map.get(&id).cloned().unwrap_or_default();
        let ld_paused = ld_paused_map.get(&id).copied().unwrap_or(false);
        machines.push(json!({
            "idx": id,
            "note": cfg_notes.get(&id).cloned().unwrap_or_default(),
            "running": running,
            "bot_name": bot_name,
            "bot_paused": bot_paused,
            "ld_name": ld_name,
            "ld_paused": ld_paused
        }));
    }
    Json(json!({
        "ok": true,
        "label": link.label,
        "can_control": link.can_control,
        "can_scripts": link.can_scripts,
        "can_sync": link.can_sync,
        "expires_at": link.expires_at,
        "machines": machines
    }))
    .into_response()
}

async fn wait_screencast_frame(
    sub: &mut Option<share::ScreencastSubscription>,
) -> Option<Arc<cdp::ScreencastFrame>> {
    match sub {
        Some(s) => {
            if s.rx.changed().await.is_ok() {
                s.rx.borrow_and_update().clone()
            } else {
                std::future::pending().await
            }
        }
        None => std::future::pending().await,
    }
}

/// 🦊 芙芙Link v5.0：WebSocket 二進位主動推流（H.264 NVENC / CDP JPEG）＋ 串行 FIFO 跟手觸控 ＋ 0ms 即時踢線
async fn api_guest_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
) -> Response {
    let ip = client_ip_from(addr, &headers);
    if guest_is_rate_limited(&st, ip).await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": "請求過於頻繁"})),
        )
            .into_response();
    }
    let link = match st.shares.validate(&token, None, false).await {
        Ok(l) => l,
        Err(msg) => {
            if is_unknown_token_err(&msg) {
                guest_record_fail(&st, ip).await;
            }
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg})))
                .into_response();
        }
    };
    let cookie_owned = cookie_hdr_str(&headers).map(|s| s.to_string());
    if !ShareManager::is_cookie_authorized(&link, cookie_owned.as_deref()) {
        return unauth_room_resp();
    }
    // P1 修補：每條訪客 WebSocket 都是 ctrl worker + 串流訂閱，必須有全域上限，
    // 否則一個合法 token 就能開幾千條連線把主機 task/memory 打爆。
    let permit = match st.guest_ws_sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"ok": false, "error": "訪客連線數過多，請稍後再試"})),
            )
                .into_response();
        }
    };
    let ws = ws
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024);
    ws.on_upgrade(move |socket| async move {
        let _permit = permit;
        handle_guest_ws(socket, st, token, cookie_owned).await;
    })
}

async fn wait_h264_frame(
    sub: &mut Option<H264Subscription>,
) -> Result<Arc<H264Frame>, tokio::sync::broadcast::error::RecvError> {
    match sub {
        Some(s) => s.rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn ws_send_timed(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocket, WsMsg>,
    msg: WsMsg,
) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), ws_tx.send(msg)).await,
        Ok(Ok(()))
    )
}

enum GuestCtrlCmd {
    Touch {
        idx: u16,
        targets: Vec<u16>,
        phase: String,
        fx: f64,
        fy: f64,
    },
    Tap {
        targets: Vec<u16>,
        fx: f64,
        fy: f64,
    },
    Text {
        idx: u16,
        text: String,
    },
    Key {
        idx: u16,
        key: String,
    },
}

async fn handle_guest_ws(
    socket: WebSocket,
    st: Arc<AppState>,
    token: String,
    cookie_hdr: Option<String>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (ime_tx, mut ime_rx) = tokio::sync::mpsc::channel::<String>(8);
    // 單連線有界串行 FIFO 控制 Worker：徹底保證 start -> move -> end 與快速打字 100% 依序送達，絕不超車卡死觸控！
    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel::<GuestCtrlCmd>(64);
    // P1 修補：kick / 收回 / 斷線後，佇列中尚未執行的指令必須立即失效，
    // 不能讓訪客在授權被撤銷後還能補送最後幾個 touch / text。
    let alive = Arc::new(AtomicBool::new(true));
    {
        let cdp_w = st.cdp.clone();
        let ime_w = ime_tx.clone();
        let alive_w = alive.clone();
        tokio::spawn(async move {
            let mut touch_starts: HashMap<u16, Instant> = HashMap::new();
            while let Some(cmd) = ctrl_rx.recv().await {
                if !alive_w.load(Ordering::SeqCst) {
                    break;
                }
                match cmd {
                    GuestCtrlCmd::Touch {
                        idx,
                        targets,
                        phase,
                        fx,
                        fy,
                    } => {
                        if phase == "start" {
                            let now = Instant::now();
                            for &t in &targets {
                                touch_starts.insert(t, now);
                            }
                        } else if phase == "end" {
                            if let Some(started) = touch_starts.get(&idx).copied() {
                                let elapsed = started.elapsed();
                                let min_hold = Duration::from_millis(55);
                                if elapsed < min_hold {
                                    sleep(min_hold - elapsed).await;
                                }
                            }
                            for &t in &targets {
                                touch_starts.remove(&t);
                            }
                        }
                        if targets.len() == 1 {
                            let _ = cdp_w
                                .touch_event_ratio(19200 + targets[0], &phase, fx, fy)
                                .await;
                        } else {
                            let futs = targets.iter().map(|&id| {
                                let c = cdp_w.clone();
                                let p = phase.clone();
                                async move {
                                    let _ = c.touch_event_ratio(19200 + id, &p, fx, fy).await;
                                }
                            });
                            futures_util::future::join_all(futs).await;
                        }
                        if phase == "end" {
                            let cdp_ime = cdp_w.clone();
                            let tx_ime = ime_w.clone();
                            tokio::spawn(async move {
                                sleep(Duration::from_millis(130)).await;
                                if let Some((input_type, placeholder)) =
                                    cdp_ime.detect_active_input(19200 + idx).await
                                {
                                    let _ = tx_ime.try_send(
                                        json!({
                                            "type": "ime",
                                            "idx": idx,
                                            "active": true,
                                            "input_type": input_type,
                                            "placeholder": placeholder
                                        })
                                        .to_string(),
                                    );
                                }
                            });
                        }
                    }
                    GuestCtrlCmd::Tap { targets, fx, fy } => {
                        if targets.len() == 1 {
                            let _ = cdp_w.tap_ratio(19200 + targets[0], fx, fy).await;
                        } else {
                            let futs = targets.iter().map(|&id| {
                                let c = cdp_w.clone();
                                async move {
                                    let _ = c.tap_ratio(19200 + id, fx, fy).await;
                                }
                            });
                            futures_util::future::join_all(futs).await;
                        }
                    }
                    GuestCtrlCmd::Text { idx, text } => {
                        let _ = cdp_w.send_text(19200 + idx, &text).await;
                    }
                    GuestCtrlCmd::Key { idx, key } => {
                        let _ = cdp_w.send_key(19200 + idx, &key).await;
                    }
                }
            }
        });
    }

    let other_for_h264: Arc<dyn Fn(u16) -> bool + Send + Sync> = {
        let sc = st.screencast.clone();
        Arc::new(move |i| sc.is_boosted_sync(i))
    };
    let other_for_sc: Arc<dyn Fn(u16) -> bool + Send + Sync> = {
        let h2 = st.h264.clone();
        Arc::new(move |i| h2.is_boosted_sync(i))
    };

    let mut kick_rx = st.shares.subscribe_kicks();
    let mut sub: Option<share::ScreencastSubscription> = None;
    let mut h264_sub: Option<H264Subscription> = None;
    let mut h264_need_key = true;
    // (idx, q, fps, nth, hd, bitrate, want_h264)
    let mut last_watch_params: (u16, u8, u16, u8, u8, u32, bool) = (0, 82, 30, 1, 1, 1800, true);
    let mut last_watch_at = Instant::now() - Duration::from_secs(1);
    let mut last_seq: u64 = 0;
    let mut last_rv_update = Instant::now() - Duration::from_secs(10);
    let mut active_touch_targets: Vec<u16> = Vec::new();
    let mut auth_tick = tokio::time::interval(Duration::from_secs(3));
    let mut status_tick = tokio::time::interval(Duration::from_millis(900));
    let mut last_offline_sent: Option<u16> = None;
    // 串流自癒：H.264 擷取暫時失敗降級 JPEG 後，自動以退避方式重試 H.264（免重開頁面）
    let mut h264_retry_at: Option<Instant> = None;
    let mut h264_retry_backoff = Duration::from_secs(12);

    loop {
        tokio::select! {
            // 0. 0ms 即時踢人／收回推播（房主按收回、踢人、改白名單時毫秒級立刻切斷！）
            kick_res = kick_rx.recv() => {
                let should_check = match kick_res {
                    Ok(kicked_tok) => kicked_tok == token,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => false,
                };
                if should_check {
                    let cur_watch_idx = h264_sub.as_ref().map(|s| s.idx).or_else(|| sub.as_ref().map(|s| s.idx));
                    match st.shares.validate(&token, cur_watch_idx, false).await {
                        Ok(link) => {
                            if !ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()) {
                                let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "unauth"}).to_string())).await;
                                break;
                            }
                        }
                        Err(msg) => {
                            let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "revoked", "error": msg}).to_string())).await;
                            break;
                        }
                    }
                }
            }

            // 1a. 收到 獨立顯卡 NVENC / libx264 H.264 硬體影片流（30~60 FPS、1/10 流量、超低延遲！）
            h264_res = wait_h264_frame(&mut h264_sub) => {
                match h264_res {
                    Ok(frame) => {
                        if h264_need_key && !frame.is_key {
                            continue;
                        }
                        h264_need_key = false;
                        last_offline_sent = None;
                        let pkt = encode_h264_ws_frame(&frame);
                        if !ws_send_timed(&mut ws_tx, WsMsg::Binary(pkt)).await {
                            break;
                        }
                        if let Some(ref hs) = h264_sub {
                            if last_rv_update.elapsed() >= Duration::from_secs(2) {
                                st.recent_viewed.write().await.insert(hs.idx, Instant::now());
                                last_rv_update = Instant::now();
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // 慢網自動跳過舊幀，等下一個 IDR 關鍵幀（≤1秒）無縫恢復，零延遲累積！
                        h264_need_key = true;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        // 頻道關閉時自動依狀態重連或降級至 CDP JPEG，徹底杜絕黑屏假死！
                        let want_fb = h264_sub
                            .as_ref()
                            .map(|h| h.fallback_jpeg.load(Ordering::Relaxed))
                            .unwrap_or(true);
                        drop(h264_sub.take());
                        let (idx, q, fps, nth, hd, br, want_h264) = last_watch_params;
                        if idx > 0 {
                            let auth_ok = match st.shares.validate(&token, Some(idx), false).await {
                                Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                Err(_) => false,
                            };
                            if !auth_ok {
                                let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "unauth"}).to_string())).await;
                                break;
                            }
                            if !want_fb && want_h264 && st.h264.is_available() {
                                if let Ok(hs) = st
                                    .h264
                                    .subscribe(idx, fps, br, hd, st.cdp.clone(), st.mgr.clone(), other_for_h264.clone())
                                    .await
                                {
                                    h264_need_key = true;
                                    h264_sub = Some(hs);
                                    h264_retry_at = None;
                                    h264_retry_backoff = Duration::from_secs(12);
                                    let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "watching", "idx": idx, "fps": fps, "codec": "h264"}).to_string())).await;
                                    continue;
                                }
                            }
                            let s = st
                                .screencast
                                .subscribe(idx, q, nth, fps, hd, st.cdp.clone(), st.mgr.clone(), other_for_sc.clone())
                                .await;
                            sub = Some(s);
                            if want_h264 {
                                h264_retry_at = Some(Instant::now() + h264_retry_backoff);
                                h264_retry_backoff = (h264_retry_backoff * 2).min(Duration::from_secs(60));
                            }
                            let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "watching", "idx": idx, "fps": fps, "codec": "jpeg"}).to_string())).await;
                        }
                    }
                }
            }

            // 1b. 收到 Chrome CDP 主動推送的最新 JPEG 幀（降級備援／隱藏視窗專用）
            maybe_frame = wait_screencast_frame(&mut sub) => {
                if let Some(frame) = maybe_frame {
                    if frame.seq != last_seq {
                        last_seq = frame.seq;
                        last_offline_sent = None;
                        let pkt = encode_ws_binary_frame(frame.game_ratio, &frame.jpeg);
                        if !ws_send_timed(&mut ws_tx, WsMsg::Binary(pkt)).await {
                            break;
                        }
                        if let Some(ref s) = sub {
                            if last_rv_update.elapsed() >= Duration::from_secs(2) {
                                st.recent_viewed.write().await.insert(s.idx, Instant::now());
                                last_rv_update = Instant::now();
                            }
                        }
                    }
                }
            }

            // 2. 離線偵測 ＋ H.264 隱藏視窗自動無縫切回 CDP JPEG 備援（切換前複驗授權）
            _ = status_tick.tick() => {
                if let Some(ref hs) = h264_sub {
                    if hs.fallback_jpeg.load(Ordering::Relaxed) {
                        let (idx, q, fps, nth, hd, _, _) = last_watch_params;
                        drop(h264_sub.take());
                        if idx > 0 {
                            let auth_ok = match st.shares.validate(&token, Some(idx), false).await {
                                Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                Err(_) => false,
                            };
                            if !auth_ok {
                                let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "unauth"}).to_string())).await;
                                break;
                            }
                            let s = st
                                .screencast
                                .subscribe(idx, q, nth, fps, hd, st.cdp.clone(), st.mgr.clone(), other_for_sc.clone())
                                .await;
                            sub = Some(s);
                            if last_watch_params.6 {
                                h264_retry_at = Some(Instant::now() + h264_retry_backoff);
                                h264_retry_backoff = (h264_retry_backoff * 2).min(Duration::from_secs(60));
                            }
                            let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "watching", "idx": idx, "fps": fps, "codec": "jpeg"}).to_string())).await;
                        }
                    }
                } else if let Some(sub_idx) = sub.as_ref().map(|s| s.idx) {
                    if !sub.as_ref().map(|s| s.online.load(Ordering::Relaxed)).unwrap_or(false)
                        && last_offline_sent != Some(sub_idx)
                    {
                        last_offline_sent = Some(sub_idx);
                        let msg = json!({"type": "offline", "idx": sub_idx}).to_string();
                        if !ws_send_timed(&mut ws_tx, WsMsg::Text(msg)).await {
                            break;
                        }
                    }
                    // 自癒重試：JPEG 備援穩定後，退避重試 H.264，成功就無縫切回高清硬解。
                    let retry_due = h264_retry_at.map(|t| Instant::now() >= t).unwrap_or(false);
                    if retry_due && last_watch_params.6 && st.h264.is_available() {
                        let (idx, _, fps, _, hd, br, _) = last_watch_params;
                        if idx > 0 && BrowserManager::is_cdp_alive_async(19200 + idx).await {
                            let auth_ok = match st.shares.validate(&token, Some(idx), false).await {
                                Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                Err(_) => false,
                            };
                            if !auth_ok {
                                let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "unauth"}).to_string())).await;
                                break;
                            }
                            match st
                                .h264
                                .subscribe(idx, fps, br, hd, st.cdp.clone(), st.mgr.clone(), other_for_h264.clone())
                                .await
                            {
                                Ok(hs) => {
                                    drop(sub.take());
                                    h264_sub = Some(hs);
                                    h264_need_key = true;
                                    h264_retry_at = None;
                                    // 不在訂閱成功時歸零退避：老闆鍵／隱藏視窗會秒 fallback，
                                    // 歸零會變成每 12 秒重建一次 ffmpeg。等使用者主動 watch 再歸零。
                                    let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "watching", "idx": idx, "fps": fps, "codec": "h264"}).to_string())).await;
                                }
                                Err(_) => {
                                    h264_retry_at = Some(Instant::now() + h264_retry_backoff);
                                    h264_retry_backoff = (h264_retry_backoff * 2).min(Duration::from_secs(60));
                                }
                            }
                        } else {
                            h264_retry_at = Some(Instant::now() + Duration::from_secs(30));
                        }
                    }
                }
            }

            // 2b. 遊戲輸入框焦點偵測回報（通知手機自動滑出底部快捷打字條）
            Some(ime_json) = ime_rx.recv() => {
                if !ws_send_timed(&mut ws_tx, WsMsg::Text(ime_json)).await {
                    break;
                }
            }

            // 3. 每 3 秒定期複驗小房間權限與 Cookie（兜底過期時間）
            _ = auth_tick.tick() => {
                let cur_watch_idx = h264_sub.as_ref().map(|s| s.idx).or_else(|| sub.as_ref().map(|s| s.idx));
                match st.shares.validate(&token, cur_watch_idx, false).await {
                    Ok(link) => {
                        if !ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()) {
                            let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "unauth"}).to_string())).await;
                            break;
                        }
                    }
                    Err(msg) => {
                        let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "revoked", "error": msg}).to_string())).await;
                        break;
                    }
                }
            }

            // 4. 收到訪客端控制指令（切台／改畫質／即時跟手觸控／心跳測速）
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(WsMsg::Text(txt))) => {
                        let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue; };
                        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        match kind {
                            "ping" => {
                                let t = v.get("t").cloned().unwrap_or(json!(0));
                                if !ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "pong", "t": t}).to_string())).await {
                                    break;
                                }
                            }
                            "pause" => {
                                drop(h264_sub.take());
                                drop(sub.take());
                                last_watch_params.0 = 0;
                                last_seq = 0;
                                last_offline_sent = None;
                                h264_retry_at = None;
                                h264_retry_backoff = Duration::from_secs(12);
                            }
                            "watch" => {
                                let idx = v.get("idx").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                                if idx == 0 { continue; }
                                // 同台 150ms 防抖，防止連點畫質鈕短時間重啟多支 ffmpeg
                                if idx == last_watch_params.0 && last_watch_at.elapsed() < Duration::from_millis(150) {
                                    continue;
                                }
                                let link = match st.shares.validate(&token, Some(idx), false).await {
                                    Ok(link) => {
                                        if !ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()) {
                                            let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "unauth"}).to_string())).await;
                                            break;
                                        }
                                        link
                                    }
                                    Err(msg) => {
                                        let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "revoked", "error": msg}).to_string())).await;
                                        break;
                                    }
                                };
                                let q = v.get("q").and_then(|x| x.as_u64()).unwrap_or(82) as u8;
                                let mut fps = v.get("fps").and_then(|x| x.as_u64()).unwrap_or(30) as u16;
                                let nth = v.get("every_nth").and_then(|x| x.as_u64()).unwrap_or(1) as u8;
                                let mut hd = v.get("hd").and_then(|x| x.as_u64()).unwrap_or(1) as u8;
                                let mut bitrate = v.get("bitrate").and_then(|x| x.as_u64()).unwrap_or(1800) as u32;
                                // 僅觀戰訪客無權放大房主桌面視窗或搶佔 60FPS 高碼率資源
                                if !link.can_control {
                                    hd = 0;
                                    fps = fps.min(30);
                                    bitrate = bitrate.min(1800);
                                }
                                let want_codec = v.get("codec").and_then(|x| x.as_str()).unwrap_or("jpeg");
                                let want_h264 = want_codec == "h264";
                                let is_heal = v.get("heal").and_then(|x| x.as_u64()).unwrap_or(0) == 1;
                                last_watch_params = (idx, q, fps, nth, hd, bitrate, want_h264);
                                last_watch_at = Instant::now();
                                if !is_heal {
                                    h264_retry_at = None;
                                    h264_retry_backoff = Duration::from_secs(12);
                                }

                                // 先釋放舊訂閱再建立新訂閱
                                drop(h264_sub.take());
                                drop(sub.take());
                                last_seq = 0;
                                last_offline_sent = None;
                                st.recent_viewed.write().await.insert(idx, Instant::now());

                                if want_h264 && st.h264.is_available() {
                                    match st
                                        .h264
                                        .subscribe(idx, fps, bitrate, hd, st.cdp.clone(), st.mgr.clone(), other_for_h264.clone())
                                        .await
                                    {
                                        Ok(hs) => {
                                            h264_need_key = true;
                                            let init_key = hs.latest_key.read().await.clone();
                                            if let Some(kf) = init_key {
                                                h264_need_key = false;
                                                let pkt = encode_h264_ws_frame(&kf);
                                                if !ws_send_timed(&mut ws_tx, WsMsg::Binary(pkt)).await {
                                                    break;
                                                }
                                            }
                                            h264_sub = Some(hs);
                                            if !is_heal {
                                                h264_retry_backoff = Duration::from_secs(12);
                                            }
                                            let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "watching", "idx": idx, "fps": fps, "codec": "h264"}).to_string())).await;
                                            continue;
                                        }
                                        Err(_) => {
                                            // 第一次就訂閱失敗（NVENC 滿／ffmpeg 暫時失敗）也要排退避重試，不能永遠卡 JPEG。
                                            h264_retry_at = Some(Instant::now() + h264_retry_backoff);
                                            h264_retry_backoff = (h264_retry_backoff * 2).min(Duration::from_secs(60));
                                        }
                                    }
                                }

                                let s = st
                                    .screencast
                                    .subscribe(idx, q, nth, fps, hd, st.cdp.clone(), st.mgr.clone(), other_for_sc.clone())
                                    .await;
                                let init_frame = s.rx.borrow().clone();
                                if let Some(frame) = init_frame {
                                    last_seq = frame.seq;
                                    let pkt = encode_ws_binary_frame(frame.game_ratio, &frame.jpeg);
                                    if !ws_send_timed(&mut ws_tx, WsMsg::Binary(pkt)).await {
                                        break;
                                    }
                                }
                                sub = Some(s);
                                let _ = ws_send_timed(&mut ws_tx, WsMsg::Text(json!({"type": "watching", "idx": idx, "fps": fps, "codec": "jpeg"}).to_string())).await;
                            }
                            "touch" => {
                                let phase = v.get("phase").and_then(|x| x.as_str()).unwrap_or("");
                                let idx = v.get("idx").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                                if idx == 0 || !matches!(phase, "start" | "move" | "end") {
                                    continue;
                                }
                                let fx = v.get("fx").and_then(|x| x.as_f64()).unwrap_or(0.5);
                                let fy = v.get("fy").and_then(|x| x.as_f64()).unwrap_or(0.5);
                                if !fx.is_finite() || !fy.is_finite() {
                                    continue;
                                }
                                let fx = fx.clamp(0.0, 1.0);
                                let fy = fy.clamp(0.0, 1.0);
                                let mut targets = vec![idx];
                                if let Some(arr) = v.get("sync_ids").and_then(|x| x.as_array()) {
                                    // P1 修補：上限 32 台，並用 HashSet 去重，避免 O(n²) 與無限長陣列 DoS。
                                    if arr.len() > 32 {
                                        continue;
                                    }
                                    let mut seen: HashSet<u16> = HashSet::new();
                                    seen.insert(idx);
                                    for item in arr {
                                        if let Some(id) = item.as_u64() {
                                            let id = id as u16;
                                            if id > 0 && seen.insert(id) {
                                                targets.push(id);
                                            }
                                        }
                                    }
                                }
                                let need_sync = targets.len() > 1;
                                let ok_auth = match st.shares.validate_multi(&token, &targets, true, false, need_sync).await {
                                    Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                    Err(_) => false,
                                };
                                if !ok_auth {
                                    continue;
                                }
                                if phase == "start" {
                                    active_touch_targets = targets.clone();
                                } else if phase == "end" {
                                    active_touch_targets.clear();
                                }
                                // 佇列擁塞時優先丟棄 move 保留 start/end，確保手指絕不卡死！
                                if phase == "move" && ctrl_tx.capacity() < 20 {
                                    continue;
                                }
                                let cmd = GuestCtrlCmd::Touch {
                                    idx,
                                    targets,
                                    phase: phase.to_string(),
                                    fx,
                                    fy,
                                };
                                if phase == "end" {
                                    let _ = tokio::time::timeout(Duration::from_millis(200), ctrl_tx.send(cmd)).await;
                                } else {
                                    let _ = ctrl_tx.try_send(cmd);
                                }
                            }
                            "text" => {
                                let idx = v.get("idx").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                                let raw_txt = v.get("text").and_then(|x| x.as_str()).unwrap_or("");
                                if idx == 0 || raw_txt.is_empty() { continue; }
                                let ok_auth = match st.shares.validate(&token, Some(idx), true).await {
                                    Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                    Err(_) => false,
                                };
                                if !ok_auth { continue; }
                                let clean: String = raw_txt.chars().take(120).collect();
                                let _ = ctrl_tx.try_send(GuestCtrlCmd::Text { idx, text: clean });
                            }
                            "key" => {
                                let idx = v.get("idx").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                                let key = v.get("key").and_then(|x| x.as_str()).unwrap_or("");
                                if idx == 0 || !matches!(key, "Backspace" | "Enter" | "Escape" | "Tab") {
                                    continue;
                                }
                                let ok_auth = match st.shares.validate(&token, Some(idx), true).await {
                                    Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                    Err(_) => false,
                                };
                                if !ok_auth { continue; }
                                let _ = ctrl_tx.try_send(GuestCtrlCmd::Key { idx, key: key.to_string() });
                            }
                            "tap" => {
                                let idx = v.get("idx").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                                if idx == 0 { continue; }
                                let fx = v.get("fx").and_then(|x| x.as_f64()).unwrap_or(0.5);
                                let fy = v.get("fy").and_then(|x| x.as_f64()).unwrap_or(0.5);
                                if !fx.is_finite() || !fy.is_finite() {
                                    continue;
                                }
                                let fx = fx.clamp(0.0, 1.0);
                                let fy = fy.clamp(0.0, 1.0);
                                let mut targets = vec![idx];
                                if let Some(arr) = v.get("sync_ids").and_then(|x| x.as_array()) {
                                    // P1 修補：上限 32 台，並用 HashSet 去重，避免 O(n²) 與無限長陣列 DoS。
                                    if arr.len() > 32 {
                                        continue;
                                    }
                                    let mut seen: HashSet<u16> = HashSet::new();
                                    seen.insert(idx);
                                    for item in arr {
                                        if let Some(id) = item.as_u64() {
                                            let id = id as u16;
                                            if id > 0 && seen.insert(id) {
                                                targets.push(id);
                                            }
                                        }
                                    }
                                }
                                let need_sync = targets.len() > 1;
                                let ok_auth = match st.shares.validate_multi(&token, &targets, true, false, need_sync).await {
                                    Ok(link) => ShareManager::is_cookie_authorized(&link, cookie_hdr.as_deref()),
                                    Err(_) => false,
                                };
                                if !ok_auth { continue; }
                                let _ = ctrl_tx.try_send(GuestCtrlCmd::Tap { targets, fx, fy });
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(WsMsg::Ping(payload))) => {
                        let _ = ws_send_timed(&mut ws_tx, WsMsg::Pong(payload)).await;
                    }
                    Some(Ok(WsMsg::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }

    // 先讓 ctrl worker 停止處理佇列中的殘留指令，再釋放觸控。
    alive.store(false, Ordering::SeqCst);

    // 若訪客在拖曳途中斷線，自動釋放未抬起的手指，絕不留卡死觸控！
    for id in active_touch_targets {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            cdp.release_stuck_touch(19200 + id).await;
        });
    }
}

async fn api_guest_shot(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    Path((token, idx)): Path<(String, u16)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ip = client_ip_from(addr, &headers);
    if guest_is_rate_limited(&st, ip).await {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok": false, "error": "請求過於頻繁"}))).into_response();
    }
    let link = match st.shares.validate(&token, Some(idx), false).await {
        Ok(l) => l,
        Err(msg) => {
            if is_unknown_token_err(&msg) {
                guest_record_fail(&st, ip).await;
            }
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    // P1 修補：合法訪客也不能無限併發拉圖；最多 8 張同時打 CDP。
    let _permit = match st.guest_shot_sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"ok": false, "error": "截圖請求過多，請稍後再試"})),
            )
                .into_response();
        }
    };
    let is_thumb = q
        .get("thumb")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    // 多窗縮圖牆輪詢絕不寫入 recent_viewed，保護全機背景 2FPS 省電降幀不被癱瘓！
    if !is_thumb {
        st.recent_viewed.write().await.insert(idx, Instant::now());
    }
    let default_q = if is_thumb { 45 } else { 86 };
    let quality: u8 = q
        .get("q")
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_q)
        .clamp(if is_thumb { 25 } else { 35 }, 96);
    match st.frames.get_frame(&st.cdp, idx, quality).await {
        Ok((bytes, game_ratio)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    header::HeaderName::from_static("x-fufu-game-ratio"),
                    HeaderValue::from_str(&format!("{:.5}", game_ratio))
                        .unwrap_or_else(|_| HeaderValue::from_static("0.88043")),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    }
}

#[derive(Deserialize)]
struct GuestTapReq {
    idx: u16,
    fx: f64,
    fy: f64,
    #[serde(default)]
    sync_ids: Vec<u16>,
}

#[derive(Deserialize)]
struct GuestSwipeReq {
    idx: u16,
    fx1: f64,
    fy1: f64,
    fx2: f64,
    fy2: f64,
    #[serde(default)]
    sync_ids: Vec<u16>,
}

async fn api_guest_tap(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<GuestTapReq>,
) -> Response {
    if req.sync_ids.len() > 32 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "sync_ids 超過 32 台上限"}))).into_response();
    }
    let mut targets = vec![req.idx];
    let mut seen: HashSet<u16> = HashSet::new();
    seen.insert(req.idx);
    for id in req.sync_ids {
        if id != req.idx && seen.insert(id) {
            targets.push(id);
        }
    }
    let need_sync = targets.len() > 1;
    let link = match st
        .shares
        .validate_multi(&token, &targets, true, false, need_sync)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let _permit = match st.guest_ctrl_sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok": false, "error": "操作過於頻繁"}))).into_response();
        }
    };
    let now = Instant::now();
    {
        let mut rv = st.recent_viewed.write().await;
        for &id in &targets {
            rv.insert(id, now);
        }
    }
    if !req.fx.is_finite() || !req.fy.is_finite() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "無效座標"}))).into_response();
    }
    let fx = req.fx.clamp(0.0, 1.0);
    let fy = req.fy.clamp(0.0, 1.0);
    let mut handles = Vec::new();
    for id in targets {
        let cdp = st.cdp.clone();
        handles.push(tokio::spawn(async move {
            cdp.tap_ratio(19200 + id, fx, fy).await.is_ok()
        }));
    }
    let mut ok_cnt = 0usize;
    for h in handles {
        if matches!(h.await, Ok(true)) {
            ok_cnt += 1;
        }
    }
    Json(json!({"ok": ok_cnt > 0, "count": ok_cnt})).into_response()
}

async fn api_guest_swipe(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<GuestSwipeReq>,
) -> Response {
    if req.sync_ids.len() > 32 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "sync_ids 超過 32 台上限"}))).into_response();
    }
    let mut targets = vec![req.idx];
    let mut seen: HashSet<u16> = HashSet::new();
    seen.insert(req.idx);
    for id in req.sync_ids {
        if id != req.idx && seen.insert(id) {
            targets.push(id);
        }
    }
    let need_sync = targets.len() > 1;
    let link = match st
        .shares
        .validate_multi(&token, &targets, true, false, need_sync)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let _permit = match st.guest_ctrl_sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"ok": false, "error": "操作過於頻繁"}))).into_response();
        }
    };
    let now = Instant::now();
    {
        let mut rv = st.recent_viewed.write().await;
        for &id in &targets {
            rv.insert(id, now);
        }
    }
    if !req.fx1.is_finite() || !req.fy1.is_finite() || !req.fx2.is_finite() || !req.fy2.is_finite() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "無效座標"}))).into_response();
    }
    let (fx1, fy1, fx2, fy2) = (
        req.fx1.clamp(0.0, 1.0),
        req.fy1.clamp(0.0, 1.0),
        req.fx2.clamp(0.0, 1.0),
        req.fy2.clamp(0.0, 1.0),
    );
    let mut handles = Vec::new();
    for id in targets {
        let cdp = st.cdp.clone();
        handles.push(tokio::spawn(async move {
            cdp.swipe_ratio(19200 + id, fx1, fy1, fx2, fy2).await.is_ok()
        }));
    }
    let mut ok_cnt = 0usize;
    for h in handles {
        if matches!(h.await, Ok(true)) {
            ok_cnt += 1;
        }
    }
    Json(json!({"ok": ok_cnt > 0, "count": ok_cnt})).into_response()
}

// --- 小房間授權腳本 / 錄製 API（嚴格鎖死於 can_scripts == true 且僅限本房間 allowed_ids！）---

async fn api_guest_scripts_list(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
) -> Response {
    let link = match st.shares.validate(&token, None, false).await {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    if !link.can_scripts {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "此小房間未開放使用腳本功能"})),
        )
            .into_response();
    }
    let defs = st.scripts.load_scripts();
    // P1 修補：訪客版只回安全欄位，絕不洩漏本機 script_path / args_template / read_args。
    let scripts: Vec<Value> = defs
        .into_iter()
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name,
                "desc": d.desc,
                "params": d.params,
            })
        })
        .collect();
    // 僅回傳本房間 allowed_ids 內的任務，絕不洩漏房間外其他台！
    let tasks: Vec<_> = st
        .scripts
        .summaries()
        .await
        .into_iter()
        .filter(|t| link.allowed_ids.contains(&t.idx))
        .collect();
    let records = LdRecordPlayer::list_records();
    let ld_playing: HashMap<u16, String> = st
        .ldrec
        .status_map()
        .await
        .into_iter()
        .filter(|(k, _)| link.allowed_ids.contains(k))
        .collect();
    let ld_paused: HashMap<u16, bool> = st
        .ldrec
        .paused_map()
        .await
        .into_iter()
        .filter(|(k, _)| link.allowed_ids.contains(k))
        .collect();
    Json(json!({
        "ok": true,
        "scripts": scripts,
        "tasks": tasks,
        "records": records,
        "ld_playing": ld_playing,
        "ld_paused": ld_paused
    }))
    .into_response()
}

async fn api_guest_script_run(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<ScriptRunReq>,
) -> Response {
    let link = match st
        .shares
        .validate_multi(&token, &req.ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let mgr_arc = st.mgr.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = mgr_arc.blocking_read().list_status();
    })
    .await;
    let mut results = Vec::new();
    for idx in req.ids {
        match st
            .scripts
            .run_script(idx, req.script_id, req.params.clone(), req.read_only)
            .await
        {
            Ok(msg) => results.push(json!({"idx": idx, "ok": true, "msg": msg})),
            Err(err) => results.push(json!({"idx": idx, "ok": false, "err": err})),
        }
    }
    Json(json!({"ok": true, "results": results})).into_response()
}

async fn api_guest_script_stop(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<IdsReq>,
) -> Response {
    let link = match st
        .shares
        .validate_multi(&token, &req.ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    for &idx in &req.ids {
        let _ = st.scripts.stop_for_idx(idx).await;
    }
    for idx in req.ids {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            cdp.release_stuck_touch(19200 + idx).await;
        });
    }
    Json(json!({"ok": true})).into_response()
}

fn sanitize_guest_ids(raw: &[u16]) -> Result<Vec<u16>, &'static str> {
    if raw.len() > 128 {
        return Err("單次請求台數過多");
    }
    let mut seen = std::collections::HashSet::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len().min(64));
    for &id in raw {
        if seen.insert(id) {
            if out.len() >= 64 {
                return Err("單次請求台數超過上限 (64)");
            }
            out.push(id);
        }
    }
    Ok(out)
}

async fn api_guest_automation_pause(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<IdsReq>,
) -> Response {
    let ids = match sanitize_guest_ids(&req.ids) {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    let link = match st
        .shares
        .validate_multi(&token, &ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let mut results = Vec::new();
    for idx in ids {
        let script = st.scripts.pause_for_idx(idx).await;
        let record = st.ldrec.pause(idx).await;
        if script || record {
            let cdp = st.cdp.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(60)).await;
                cdp.release_stuck_touch(19200 + idx).await;
            });
        }
        results.push(json!({"idx": idx, "script": script, "record": record}));
    }
    Json(json!({"ok": true, "results": results})).into_response()
}

async fn api_guest_automation_resume(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<IdsReq>,
) -> Response {
    let ids = match sanitize_guest_ids(&req.ids) {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    let link = match st
        .shares
        .validate_multi(&token, &ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let mut results = Vec::new();
    for idx in ids {
        results.push(json!({
            "idx": idx,
            "script": st.scripts.resume_for_idx(idx).await,
            "record": st.ldrec.resume(idx).await
        }));
    }
    Json(json!({"ok": true, "results": results})).into_response()
}

async fn api_guest_automation_toggle_pause(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<AutomationToggleReq>,
) -> Response {
    let ids = match sanitize_guest_ids(&req.ids) {
        Ok(v) => v,
        Err(msg) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    let link = match st
        .shares
        .validate_multi(&token, &ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let scope_script = req.engine.as_deref() != Some("record");
    let scope_record = req.engine.as_deref() != Some("script");
    let mut results = Vec::new();
    for idx in ids {
        let (s_running, s_paused, _) = st.scripts.state(idx).await;
        let r_playing = st.ldrec.is_playing(idx).await;
        let r_paused = st.ldrec.is_paused(idx).await;
        let any_running = (scope_script && s_running) || (scope_record && r_playing);
        let any_paused = (scope_script && s_paused) || (scope_record && r_paused);
        let script = if scope_script && s_running {
            if s_paused { st.scripts.resume_for_idx(idx).await } else { st.scripts.pause_for_idx(idx).await }
        } else { false };
        let record = if scope_record && r_playing {
            if r_paused { st.ldrec.resume(idx).await } else { st.ldrec.pause(idx).await }
        } else { false };
        let did_pause = (scope_script && s_running && !s_paused && script)
            || (scope_record && r_playing && !r_paused && record);
        if did_pause {
            let cdp = st.cdp.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(60)).await;
                cdp.release_stuck_touch(19200 + idx).await;
            });
        }
        results.push(json!({
            "idx": idx,
            "script": script,
            "record": record,
            "any_running": any_running,
            "was_paused": any_paused,
            "did_pause": did_pause
        }));
    }
    Json(json!({"ok": true, "results": results})).into_response()
}

async fn api_guest_script_log(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path((token, idx)): Path<(String, u16)>,
) -> Response {
    let link = match st
        .shares
        .validate_multi(&token, &[idx], false, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    Json(st.scripts.get_log(idx).await).into_response()
}

async fn api_guest_ldrecord_play(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<LdRecPlayReq>,
) -> Response {
    let link = match st
        .shares
        .validate_multi(&token, &req.ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let loop_mode = req.loop_mode.unwrap_or_else(|| "count".to_string());
    let loops = req.loops.unwrap_or(1);
    let duration_min = req.duration_min.unwrap_or(10);
    let loop_interval_ms = req.loop_interval_ms.unwrap_or(0);
    let speed = req.speed.unwrap_or(1.0);
    let is_ld_1to1 = st.mgr.read().await.settings.layout_mode == "ld_1to1";
    let top_bar_pct = if is_ld_1to1 {
        0.0
    } else if req.strip_chrome_bar.unwrap_or(true) {
        0.125
    } else {
        0.0
    };
    let aspect_fit = if is_ld_1to1 {
        false
    } else {
        req.aspect_fit.unwrap_or(true)
    };
    let mut results = Vec::new();
    for idx in req.ids {
        let opts = PlayOptions {
            file_name: req.file_name.clone(),
            loop_mode: loop_mode.clone(),
            loops,
            duration_min,
            loop_interval_ms,
            speed,
            swipe_scale: req.swipe_scale.unwrap_or(1.0).clamp(0.5, 2.5),
            top_bar_pct,
            offset_x_pct: 0.0,
            offset_y_pct: 0.0,
            aspect_fit,
            show_dot: false,
        };
        match st.ldrec.play(st.cdp.clone(), None, idx, opts).await {
            Ok(cnt) => results.push(json!({"idx": idx, "ok": true, "actions": cnt})),
            Err(e) => results.push(json!({"idx": idx, "ok": false, "error": e})),
        }
    }
    Json(json!({"ok": true, "results": results})).into_response()
}

async fn api_guest_ldrecord_stop(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<IdsReq>,
) -> Response {
    let link = match st
        .shares
        .validate_multi(&token, &req.ids, true, true, false)
        .await
    {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let mut stopped_ids = Vec::new();
    for idx in req.ids {
        if st.ldrec.stop(idx).await {
            stopped_ids.push(idx);
        }
    }
    for idx in stopped_ids {
        let cdp = st.cdp.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(60)).await;
            cdp.release_stuck_touch(19200 + idx).await;
        });
    }
    Json(json!({"ok": true})).into_response()
}

async fn api_guest_text(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<TextReq>,
) -> Response {
    let link = match st.shares.validate(&token, Some(req.idx), true).await {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let clean: String = req.text.chars().take(120).collect();
    let ok = st.cdp.send_text(19200 + req.idx, &clean).await.is_ok();
    Json(json!({"ok": ok})).into_response()
}

async fn api_guest_key(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<KeyReq>,
) -> Response {
    let link = match st.shares.validate(&token, Some(req.idx), true).await {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    if !matches!(req.key.as_str(), "Backspace" | "Enter" | "Escape" | "Tab") {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "不支援的按鍵"}))).into_response();
    }
    let ok = st.cdp.send_key(19200 + req.idx, &req.key).await.is_ok();
    Json(json!({"ok": ok})).into_response()
}

async fn api_guest_back(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<IdReq>,
) -> Response {
    let link = match st.shares.validate(&token, Some(req.idx), true).await {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let ok = st.cdp.go_back(19200 + req.idx).await.is_ok();
    Json(json!({"ok": ok})).into_response()
}

async fn api_guest_reload(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(token): Path<String>,
    Json(req): Json<IdReq>,
) -> Response {
    let link = match st.shares.validate(&token, Some(req.idx), true).await {
        Ok(l) => l,
        Err(msg) => {
            return (StatusCode::FORBIDDEN, Json(json!({"ok": false, "error": msg}))).into_response();
        }
    };
    if !ShareManager::is_cookie_authorized(&link, cookie_hdr_str(&headers)) {
        return unauth_room_resp();
    }
    let ok = st.cdp.reload(19200 + req.idx).await.is_ok();
    Json(json!({"ok": ok})).into_response()
}

async fn api_health(State(st): State<Arc<AppState>>, Path(idx): Path<u16>) -> Json<Value> {
    let h = st.cdp.health(19200 + idx).await;
    Json(serde_json::to_value(h).unwrap_or(json!({"online": false})))
}

async fn api_tap(State(st): State<Arc<AppState>>, Json(req): Json<TapReq>) -> Json<Value> {
    let mut handles = Vec::new();
    for idx in req.targets {
        let cdp = st.cdp.clone();
        let (fx, fy) = (req.fx, req.fy);
        handles.push(tokio::spawn(async move {
            (idx, cdp.tap_ratio(19200 + idx, fx, fy).await.is_ok())
        }));
    }
    let mut res = serde_json::Map::new();
    for h in handles {
        if let Ok((idx, ok)) = h.await {
            res.insert(idx.to_string(), json!(ok));
        }
    }
    Json(json!({"ok": true, "results": res}))
}

async fn api_swipe(State(st): State<Arc<AppState>>, Json(req): Json<SwipeReq>) -> Json<Value> {
    let mut handles = Vec::new();
    for idx in req.targets {
        let cdp = st.cdp.clone();
        let (fx1, fy1, fx2, fy2) = (req.fx1, req.fy1, req.fx2, req.fy2);
        handles.push(tokio::spawn(async move {
            let _ = cdp.swipe_ratio(19200 + idx, fx1, fy1, fx2, fy2).await;
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    Json(json!({"ok": true}))
}

async fn api_text(State(st): State<Arc<AppState>>, Json(req): Json<TextReq>) -> Json<Value> {
    let ok = st.cdp.send_text(19200 + req.idx, &req.text).await.is_ok();
    Json(json!({"ok": ok}))
}

async fn api_key(State(st): State<Arc<AppState>>, Json(req): Json<KeyReq>) -> Json<Value> {
    let ok = st.cdp.send_key(19200 + req.idx, &req.key).await.is_ok();
    Json(json!({"ok": ok}))
}

async fn api_back(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    let mode = st
        .cdp
        .go_back(19200 + req.idx)
        .await
        .unwrap_or_else(|_| "err".to_string());
    Json(json!({"ok": true, "mode": mode}))
}

async fn api_reload(State(st): State<Arc<AppState>>, Json(req): Json<IdReq>) -> Json<Value> {
    let ok = st.cdp.reload(19200 + req.idx).await.is_ok();
    Json(json!({"ok": ok}))
}

#[derive(Deserialize)]
struct LoginReq {
    password: String,
}

async fn pwa_manifest() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/manifest+json; charset=utf-8",
        )],
        PWA_MANIFEST,
    )
}

async fn api_login(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LoginReq>,
) -> Response {
    // P2-5 修補：Cloudflare Tunnel 進入時 addr.ip() 是 127.0.0.1，改讀 cf-connecting-ip 區分外網來源，避免外網掃描把全部人鎖死！
    let ip = if addr.ip().is_loopback() {
        headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
            .unwrap_or_else(|| addr.ip())
    } else {
        addr.ip()
    };
    {
        let mut fails = st.login_fails.lock().await;
        if let Some((cnt, since)) = fails.get(&ip) {
            if *cnt >= 5 && since.elapsed() < Duration::from_secs(300) {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"ok": false, "error": "嘗試次數過多，請 5 分鐘後再試"})),
                )
                    .into_response();
            } else if since.elapsed() >= Duration::from_secs(300) {
                fails.remove(&ip);
            }
        }
    }

    if req.password.trim() == st.remote_pass {
        st.login_fails.lock().await.remove(&ip);
        let mut resp = Json(json!({"ok": true})).into_response();
        // Cookie 僅存獨立隨機 Session Token，不再洩漏明文通行碼。
        // HTTPS（Cloudflare Tunnel / 反向代理）時自動加上 Secure，避免 LAN HTTP 或降級連線洩漏。
        let secure = if is_https_request(&headers) {
            "; Secure"
        } else {
            ""
        };
        let cookie = format!(
            "fufu_auth={}; Path=/; Max-Age=2592000; HttpOnly; SameSite=Lax{}",
            st.session_token, secure
        );
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            resp.headers_mut().insert(header::SET_COOKIE, v);
        }
        resp
    } else {
        let mut fails = st.login_fails.lock().await;
        if fails.len() >= 4096 {
            fails.retain(|_, (_, t)| t.elapsed() < Duration::from_secs(300));
            if fails.len() >= 4096 {
                fails.clear();
            }
        }
        let entry = fails.entry(ip).or_insert((0, Instant::now()));
        if entry.1.elapsed() >= Duration::from_secs(300) {
            *entry = (1, Instant::now());
        } else {
            entry.0 += 1;
        }
        Json(json!({"ok": false, "error": "通行碼錯誤，請再試一次"})).into_response()
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1:19888"
            | "localhost:19888"
            | "[::1]:19888"
            | "127.0.0.1"
            | "localhost"
            | "[::1]"
    )
}

fn is_local_origin_allowed(origin: Option<&str>) -> bool {
    match origin {
        // 瀏覽器跨站請求若沒有 Origin，不能當成本機 CLI；必須另外帶 X-Fufu-CSRF。
        None => false,
        Some(o) => o.starts_with("chrome-extension://") || ALLOWED_ORIGINS.contains(&o),
    }
}

async fn auth_layer(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    // 僅放行登入、PWA、以及獨立訪客分享路徑 (/s/:token 與 /api/guest/:token/*，內部嚴格驗證 Token 白名單！)
    if method == Method::OPTIONS
        || path == "/api/login"
        || path == "/manifest.webmanifest"
        || path.starts_with("/s/")
        || path.starts_with("/api/guest/")
    {
        return next.run(req).await;
    }

    let has_csrf = req
        .headers()
        .get("x-fufu-csrf")
        .and_then(|v| v.to_str().ok())
        == Some("1");
    let has_proxy_hdr = req.headers().contains_key("cf-connecting-ip")
        || req.headers().contains_key("x-forwarded-for")
        || req.headers().contains_key("x-forwarded-host");

    // P0 修補：loopback 不再是認證邊界。
    // 1) 直連 loopback 必須帶正確 Host（擋 DNS rebinding）。
    // 2) 瀏覽器跨站請求（Sec-Fetch-Site）除非來自本機擴充功能，一律拒絕（擋 CSRF / clickjacking / <img> DoS）。
    if addr.ip().is_loopback() && !has_proxy_hdr {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !is_loopback_host(host) {
            return (
                StatusCode::MISDIRECTED_REQUEST,
                Json(json!({"ok": false, "error": "無效的 Host"})),
            )
                .into_response();
        }

        let site = req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok());
        let cross_site = site.eq_ignore_ascii_case("cross-site")
            || site.eq_ignore_ascii_case("same-site");
        // 瀏覽器跨站且沒有 Origin 時（例如 <img>/<form>），只有帶 X-Fufu-CSRF 的
        // 本機擴充/工具才放行；一般網頁一律擋。
        let cross_ok = is_local_origin_allowed(origin) || (origin.is_none() && has_csrf);
        if cross_site && !cross_ok {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"ok": false, "error": "已阻擋跨站請求"})),
            )
                .into_response();
        }
    }

    // P0 修補：非訪客的 /api/* POST 必須帶 X-Fufu-CSRF: 1。
    // 這是給本機 UI / 擴充 / cdp_worker 用的自訂標頭；一般網頁無法在無 preflight 下送出，
    // 因此可阻擋 form / no-cors / 簡單請求 CSRF。
    let is_guest = path.starts_with("/s/") || path.starts_with("/api/guest/");
    if method == Method::POST
        && path.starts_with("/api/")
        && !is_guest
        && path != "/api/login"
        && !has_csrf
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "缺少 X-Fufu-CSRF 標頭"})),
        )
            .into_response();
    }

    let authed = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .map(|c| {
            c.split(';').any(|kv| {
                kv.trim()
                    .strip_prefix("fufu_auth=")
                    .map(|val| val == st.session_token)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);

    if addr.ip().is_loopback() && !has_proxy_hdr {
        // 本機 app window / 本機 CLI / 擴充：Host + CSRF 已驗證，允許。
        return next.run(req).await;
    }

    if authed {
        return next.run(req).await;
    }

    if path.starts_with("/api/") {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"ok": false, "error": "需要遠端驗證"})),
        )
            .into_response()
    } else {
        Html(LOGIN_HTML).into_response()
    }
}

/// 使用 Windows CNG (`BCryptGenRandom`) 產生高強度隨機 token。
/// 若 CSPRNG 不可用，直接 fail closed（panic），絕不退回可預測的 `fufu<pid>`。
fn gen_crypto_token(len: usize) -> String {
    winapi::random_alphanumeric(len).expect("系統 CSPRNG 不可用，拒絕啟動以保護 session token")
}

fn load_or_create_remote_pass(base_dir: &PathBuf) -> String {
    let p = base_dir.join("fufu_remote_pass.txt");
    if let Ok(s) = std::fs::read_to_string(&p) {
        let trimmed = s.trim().to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    let code = format!("fufu-{}", gen_crypto_token(12));
    let _ = winapi::atomic_write(&p, code.as_bytes());
    code
}

/// 嚴格 CORS 白名單：僅允許本機控台與指定 fufu_ext 擴充來源，徹底封死外部惡意網頁跨站操控！
fn apply_security_headers(resp: &mut Response, path: &str) {
    let h = resp.headers_mut();
    h.insert(
        header::HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    h.insert(
        header::HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("frame-ancestors 'none'; base-uri 'none'; object-src 'none'"),
    );
    h.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if path.starts_with("/api/") {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if path.starts_with("/s/") {
        h.insert(
            header::HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
    }
}

async fn cors_layer(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let allowed = origin
        .as_deref()
        .filter(|o| ALLOWED_ORIGINS.contains(o) || o.starts_with("chrome-extension://"))
        .and_then(|o| HeaderValue::from_str(o).ok());

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_security_headers(&mut resp, &path);
        if let Some(val) = allowed {
            let h = resp.headers_mut();
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
            h.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET,POST,OPTIONS"),
            );
            h.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type,x-fufu-csrf"),
            );
            h.insert(header::VARY, HeaderValue::from_static("Origin"));
        }
        return resp;
    }

    let mut resp = next.run(req).await;
    apply_security_headers(&mut resp, &path);
    if let Some(val) = allowed {
        let h = resp.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET,POST,OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type,x-fufu-csrf"),
        );
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    resp
}

fn detect_base_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[tokio::main]
async fn main() {
    let base_dir = detect_base_dir();
    println!("============================================================");
    println!(
        "  🦊 芙芙多開器 Fufu Browser (Rust Native v{}) — 工作目錄: {}",
        env!("CARGO_PKG_VERSION"),
        base_dir.display()
    );
    println!("============================================================");

    let browser_mgr = BrowserManager::load(base_dir.clone());
    let listen_lan = browser_mgr.settings.listen_lan;
    let block_trackers = browser_mgr.settings.block_trackers;

    let mgr = Arc::new(RwLock::new(browser_mgr));
    let wans = Arc::new(RwLock::new(Vec::new()));
    let cdp = Arc::new(CdpPool::new(block_trackers));
    let asset_cache = Arc::new(AssetCache::new(&base_dir));
    let scripts = Arc::new(ScriptRunner::new(base_dir.clone()));
    let rec = Arc::new(Recorder::new(base_dir.clone()));
    let ldrec = Arc::new(LdRecordPlayer::new());
    let sync_map = Arc::new(RwLock::new(HashMap::new()));
    let workers = Arc::new(CdpWorkerPool::new(
        asset_cache.clone(),
        cdp.clone(),
        rec.clone(),
        ldrec.clone(),
        scripts.clone(),
        mgr.clone(),
        sync_map.clone(),
    ));
    let vcdp = Arc::new(VirtualCdpHub::new());
    let remote_pass = load_or_create_remote_pass(&base_dir);
    let session_token = gen_crypto_token(32);

    // 1. 啟動內建 Rust 非同步多撥代理池（20001~20007）
    let wans_bg = wans.clone();
    tokio::spawn(async move {
        proxy::start_proxy_pool(wans_bg).await;
    });

    let state = Arc::new(AppState {
        mgr,
        wans,
        cdp,
        asset_cache,
        workers,
        vcdp,
        scripts,
        rec,
        ldrec,
        sync_map,
        recent_viewed: Arc::new(RwLock::new(HashMap::new())),
        batch_cancel: Arc::new(RwLock::new(Arc::new(AtomicBool::new(false)))),
        batch_pause: Arc::new(AtomicBool::new(false)),
        accounts_lock: Arc::new(AsyncMutex::new(())),
        pool_launch_locks: Arc::new(AsyncMutex::new(HashMap::new())),
        login_fails: Arc::new(AsyncMutex::new(HashMap::new())),
        guest_fails: Arc::new(AsyncMutex::new(HashMap::new())),
        guest_ws_sem: Arc::new(Semaphore::new(64)),
        guest_shot_sem: Arc::new(Semaphore::new(8)),
        guest_ctrl_sem: Arc::new(Semaphore::new(32)),
        hardware: Arc::new(RwLock::new(winapi::detect_hardware_profile())),
        shares: Arc::new(ShareManager::load(base_dir.clone())),
        frames: Arc::new(FrameHub::new()),
        screencast: Arc::new(ScreencastHub::new()),
        h264: Arc::new(H264StreamHub::new(base_dir.clone())),
        tunnel: Arc::new(TunnelManager::load(base_dir.clone())),
        base_dir: base_dir.clone(),
        remote_pass,
        session_token,
    });

    // 2. 背景輕量斷線/白屏守護 Watchdog（全非同步探活，不佔鎖、不阻塞 Tokio 執行緒池！）
    let wd_state = state.clone();
    tokio::spawn(async move {
        let mut fail_streak: HashMap<u16, u8> = HashMap::new();
        loop {
            sleep(Duration::from_secs(60)).await;
            let (enabled, ids) = {
                let g = wd_state.mgr.read().await;
                (
                    g.settings.watchdog_enabled,
                    g.configs.keys().copied().collect::<Vec<u16>>(),
                )
            };
            if !enabled {
                fail_streak.clear();
                continue;
            }
            for idx in ids {
                let port = 19200 + idx;
                if !BrowserManager::is_cdp_alive_async(port).await {
                    fail_streak.remove(&idx);
                    continue;
                }
                let h = wd_state.cdp.health(port).await;
                if !h.online {
                    let c = fail_streak.entry(idx).or_insert(0);
                    *c += 1;
                    if *c >= 2 {
                        let _ = wd_state.cdp.reload(port).await;
                        *c = 0;
                    }
                } else {
                    fail_streak.insert(idx, 0);
                }
            }
        }
    });

    // 3. 背景自動合併工作列圖標（像雷電一樣：所有遊戲視窗收成單一圖標群組，每 2 秒 0.3ms 增量只處理新視窗！）
    let tb_state = state.clone();
    tokio::spawn(async move {
        let mut seen = std::collections::HashSet::<isize>::new();
        sleep(Duration::from_secs(1)).await;
        loop {
            let (enabled, pids) = {
                let g = tb_state.mgr.read().await;
                (g.settings.group_taskbar, g.launched_pids.clone())
            };
            if enabled {
                seen = tokio::task::spawn_blocking(move || {
                    let _ = winapi::group_fufu_taskbar_windows(&pids, Some(&mut seen));
                    seen
                })
                .await
                .unwrap_or_default();
            } else {
                seen.clear();
            }
            sleep(Duration::from_secs(2)).await;
        }
    });

    // 4. 🔋 智慧背景自動降幀守護：前景/工具面板/遠端觀看/跑腳本/播錄製/同步從機維持原 FPS，其餘背景掛機自動降為 bg_fps (預設 2 FPS)！
    let fps_state = state.clone();
    tokio::spawn(async move {
        let mut applied_fps: HashMap<u16, u16> = HashMap::new();
        let mut last_active_at: HashMap<u16, Instant> = HashMap::new();
        sleep(Duration::from_secs(3)).await;
        loop {
            let (enabled, bg_fps, cfg_fps, pids) = {
                let g = fps_state.mgr.read().await;
                let map: HashMap<u16, u16> = g.configs.iter().map(|(&k, v)| (k, v.fps)).collect();
                (
                    g.settings.auto_bg_fps,
                    g.settings.bg_fps.clamp(1, 10),
                    map,
                    g.launched_pids.clone(),
                )
            };

            if !enabled {
                // 使用者關閉背景降幀：立刻把先前降過幀的機台恢復各自設定 FPS
                if !applied_fps.is_empty() {
                    let to_restore: Vec<(u16, u16)> = applied_fps
                        .drain()
                        .filter_map(|(idx, prev)| {
                            let normal = *cfg_fps.get(&idx).unwrap_or(&10);
                            if prev != normal {
                                Some((idx, normal))
                            } else {
                                None
                            }
                        })
                        .collect();
                    for (idx, normal) in to_restore {
                        let _ = fps_state.cdp.set_fps(19200 + idx, normal).await;
                    }
                }
                sleep(Duration::from_secs(2)).await;
                continue;
            }

            // 原生 Win32 毫秒級取得前景台號與所有運行中遊戲視窗
            let pids_for_win = pids.clone();
            let (fg_idx, running_ids) = tokio::task::spawn_blocking(move || {
                let fg = winapi::foreground_fufu_idx(&pids_for_win);
                let ids: Vec<u16> = winapi::enum_fufu_windows(&pids_for_win)
                    .into_iter()
                    .map(|w| w.idx)
                    .collect();
                (fg, ids)
            })
            .await
            .unwrap_or((None, Vec::new()));

            let now = Instant::now();
            let mut active_set = std::collections::HashSet::<u16>::new();

            // (1) 當前前景台 ＋ 其一控多同步從機
            if let Some(fg) = fg_idx {
                active_set.insert(fg);
                last_active_at.insert(fg, now);
                if let Some(slaves) = fps_state.sync_map.read().await.get(&fg) {
                    for &s in slaves {
                        active_set.insert(s);
                        last_active_at.insert(s, now);
                    }
                }
            }
            // (2) 5 秒防抖寬限期（剛切離前景不立刻降幀）
            for (&id, &t) in &last_active_at {
                if t.elapsed() < Duration::from_secs(5) {
                    active_set.insert(id);
                }
            }
            // (3) 手機遠端串流 5 秒內觀看中的機台
            {
                let mut rv = fps_state.recent_viewed.write().await;
                rv.retain(|_, t| t.elapsed() < Duration::from_secs(10));
                for (&id, &t) in rv.iter() {
                    if t.elapsed() < Duration::from_secs(5) {
                        active_set.insert(id);
                    }
                }
            }
            // (4) 正在執行自動化腳本腳本的機台
            for s in fps_state.scripts.summaries().await {
                if s.running {
                    active_set.insert(s.idx);
                }
            }
            // (5) 正在播放雷電 .record 的機台
            for idx in fps_state.ldrec.status_map().await.keys() {
                active_set.insert(*idx);
            }

            // 清理已關閉的台號記錄
            let run_set: std::collections::HashSet<u16> = running_ids.iter().copied().collect();
            applied_fps.retain(|k, _| run_set.contains(k));
            last_active_at.retain(|k, _| run_set.contains(k));

            // 僅對目標 FPS 真正發生變化的在線機台下達 set_fps（靜止時 0 次 CDP 呼叫；正在 🦊 芙芙Link 提幀觀看中的台號不降幀！）
            for idx in running_ids {
                if fps_state.screencast.is_boosted(idx).await || fps_state.h264.is_boosted(idx).await {
                    applied_fps.remove(&idx);
                    continue;
                }
                let normal = *cfg_fps.get(&idx).unwrap_or(&10);
                let target = if active_set.contains(&idx) {
                    normal
                } else {
                    bg_fps.min(normal)
                };
                if applied_fps.get(&idx) != Some(&target) {
                    if fps_state.cdp.set_fps(19200 + idx, target).await.is_ok() {
                        applied_fps.insert(idx, target);
                    }
                }
            }

            sleep(Duration::from_millis(1500)).await;
        }
    });

    // 5. 💾/🛡️ 獨立 CDP 事件 Worker 自動掛載守護（2-2 共用靜態快取 ＋ 2-3 純淨無擴充注入 ＋ 定期 LRU 清理）
    let wk_state = state.clone();
    tokio::spawn(async move {
        let mut last_prune = Instant::now();
        sleep(Duration::from_secs(2)).await;
        loop {
            let (enable_cache, enable_zero_ext, layout_mode, cfg_map, pids) = {
                let g = wk_state.mgr.read().await;
                let map: HashMap<u16, (u16, u16)> = g
                    .configs
                    .iter()
                    .map(|(&k, c)| (k, (c.wan, c.fps)))
                    .collect();
                (
                    g.settings.shared_cache,
                    (g.settings.use_chromium || g.settings.shared_gpu_pool)
                        && g.has_bundled_chromium(),
                    g.settings.layout_mode.clone(),
                    map,
                    g.launched_pids.clone(),
                )
            };

            if enable_cache || enable_zero_ext {
                let running_ids = tokio::task::spawn_blocking(move || {
                    winapi::enum_fufu_windows(&pids)
                        .into_iter()
                        .map(|w| w.idx)
                        .collect::<Vec<u16>>()
                })
                .await
                .unwrap_or_default();

                for idx in running_ids {
                    let (wan, fps) = cfg_map.get(&idx).copied().unwrap_or((1, 10));
                    wk_state
                        .workers
                        .ensure_worker(WorkerRuntimeConfig {
                            idx,
                            wan,
                            fps,
                            layout_mode: layout_mode.clone(),
                            enable_cache,
                            enable_zero_ext,
                            web_port: WEB_PORT,
                        })
                        .await;
                }
            }

            if last_prune.elapsed() >= Duration::from_secs(1800) {
                let _ = wk_state.asset_cache.prune_if_needed().await;
                last_prune = Instant::now();
            }
            sleep(Duration::from_secs(3)).await;
        }
    });

    let app = Router::new()
        .route("/", get(index_page))
        .route("/dock", get(dock_page))
        .route("/s/:token", get(share_guest_page))
        .route("/api/guest/:token/unlock", post(api_guest_unlock))
        .route("/api/guest/:token/info", get(api_guest_info))
        .route("/api/guest/:token/ws", get(api_guest_ws))
        .route("/api/guest/:token/shot/:idx", get(api_guest_shot))
        .route("/api/guest/:token/tap", post(api_guest_tap))
        .route("/api/guest/:token/swipe", post(api_guest_swipe))
        .route("/api/guest/:token/text", post(api_guest_text))
        .route("/api/guest/:token/key", post(api_guest_key))
        .route("/api/guest/:token/back", post(api_guest_back))
        .route("/api/guest/:token/reload", post(api_guest_reload))
        .route("/api/guest/:token/scripts", get(api_guest_scripts_list))
        .route("/api/guest/:token/script/run", post(api_guest_script_run))
        .route("/api/guest/:token/script/stop", post(api_guest_script_stop))
        .route("/api/guest/:token/script/log/:idx", get(api_guest_script_log))
        .route("/api/guest/:token/automation/pause", post(api_guest_automation_pause))
        .route("/api/guest/:token/automation/resume", post(api_guest_automation_resume))
        .route("/api/guest/:token/automation/toggle_pause", post(api_guest_automation_toggle_pause))
        .route("/api/guest/:token/ldrecord/play", post(api_guest_ldrecord_play))
        .route("/api/guest/:token/ldrecord/stop", post(api_guest_ldrecord_stop))
        .route("/api/shares", get(api_shares_list))
        .route("/api/shares/create", post(api_shares_create))
        .route("/api/shares/update", post(api_shares_update))
        .route("/api/shares/issue_pin", post(api_shares_issue_pin))
        .route("/api/shares/close_join", post(api_shares_close_join))
        .route("/api/shares/revoke", post(api_shares_revoke))
        .route("/api/shares/delete", post(api_shares_delete))
        .route("/api/tunnel/status", get(api_tunnel_status))
        .route("/api/tunnel/start", post(api_tunnel_start))
        .route("/api/tunnel/stop", post(api_tunnel_stop))
        .route("/api/tunnel/custom_url", post(api_tunnel_set_url))
        .route("/api/dock/status/:idx", get(api_dock_status))
        .route("/api/sync/:idx", get(api_sync_get))
        .route("/api/sync", post(api_sync_set))
        .route("/api/sync/tap", post(api_sync_tap))
        .route("/api/sync/swipe", post(api_sync_swipe))
        .route("/manifest.webmanifest", get(pwa_manifest))
        .route("/api/login", post(api_login))
        .route("/api/overview", get(api_overview))
        .route("/api/hardware", get(api_hardware_get))
        .route("/api/presets", get(api_presets_list))
        .route("/api/preset/save", post(api_preset_save))
        .route("/api/preset/apply", post(api_preset_apply))
        .route("/api/preset/apply_builtin", post(api_preset_apply_builtin))
        .route("/api/preset/delete", post(api_preset_delete))
        .route("/api/preset/import", post(api_preset_import))
        .route("/api/cache/stats", get(api_cache_stats))
        .route("/api/cache/prune", post(api_cache_prune))
        .route("/api/cache/clear", post(api_cache_clear))
        .route("/api/panic_stop", post(api_panic_stop))
        .route("/api/ldrecord/prefs", get(api_ldrecord_prefs_get).post(api_ldrecord_prefs_set))
        .route("/api/settings", get(api_settings_get).post(api_settings_set))
        .route("/api/wans/refresh", post(api_refresh_wans))
        .route("/api/launch", post(api_launch))
        .route("/api/stop", post(api_stop))
        .route("/api/config", post(api_config_update))
        .route("/api/add", post(api_add_instance))
        .route("/api/fps", post(api_set_fps_batch))
        .route("/api/low_dpr", post(api_set_low_dpr_batch))
        .route("/api/igpu", post(api_set_igpu_batch))
        .route("/api/front", post(api_front))
        .route("/api/tile", post(api_tile))
        .route("/api/windows/save", post(api_windows_save))
        .route("/api/windows/restore", post(api_windows_restore))
        .route("/api/windows/visibility", post(api_windows_visibility))
        .route("/api/windows/group_taskbar", post(api_windows_group_taskbar))
        .route("/api/shot/:idx", get(api_shot))
        .route("/api/shot/save", post(api_shot_save))
        .route("/api/health/:idx", get(api_health))
        .route("/api/tap", post(api_tap))
        .route("/api/swipe", post(api_swipe))
        .route("/api/text", post(api_text))
        .route("/api/key", post(api_key))
        .route("/api/back", post(api_back))
        .route("/api/reload", post(api_reload))
        .route("/api/scripts", get(api_scripts_list))
        .route("/api/script/run", post(api_script_run))
        .route("/api/script/batch", post(api_script_batch))
        .route("/api/script/batch_pause", post(api_script_batch_pause))
        .route("/api/script/stop", post(api_script_stop))
        .route("/api/script/stop_all", post(api_script_stop_all))
        .route("/api/script/log/:idx", get(api_script_log))
        .route("/api/automation/pause", post(api_automation_pause))
        .route("/api/automation/resume", post(api_automation_resume))
        .route("/api/automation/toggle_pause", post(api_automation_toggle_pause))
        .route("/api/ldrecords", get(api_ldrecords_list))
        .route("/api/ldrecord/play", post(api_ldrecord_play))
        .route("/api/ldrecord/stop", post(api_ldrecord_stop))
        .route("/api/ldrecord/rec/start", post(api_ldrecord_rec_start))
        .route("/api/ldrecord/rec/stop", post(api_ldrecord_rec_stop))
        .route("/api/ldrecord/rec/state/:idx", get(api_ldrecord_rec_state))
        .route("/api/ldrecord/merge", post(api_ldrecord_merge))
        .route("/api/ldrecord/rename", post(api_ldrecord_rename))
        .route("/api/ldrecord/duplicate", post(api_ldrecord_duplicate))
        .route("/api/ldrecord/delete", post(api_ldrecord_delete))
        .route("/api/ldrecord/open_dir", post(api_ldrecord_open_dir))
        .route("/api/rec/start", post(api_rec_start))
        .route("/api/rec/stop", post(api_rec_stop))
        .route("/api/rec/state/:idx", get(api_rec_state))
        .route("/api/rec/event", post(api_rec_event))
        .route("/api/rec/replay", post(api_rec_replay))
        .route("/api/rec/replay/stop", post(api_rec_replay_stop))
        .route("/api/rec/generate", post(api_rec_generate))
        .route("/api/ai/config", get(api_ai_config_get).post(api_ai_config_set))
        .route("/api/account/:idx", get(api_account_get))
        .route("/api/account", post(api_account_save))
        .route("/api/migrate", post(api_migrate))
        .route("/api/shutdown", post(api_shutdown))
        .layer(middleware::from_fn_with_state(state.clone(), auth_layer))
        .layer(middleware::from_fn(cors_layer))
        .with_state(state.clone());

    let bind = if listen_lan {
        format!("0.0.0.0:{}", WEB_PORT)
    } else {
        format!("127.0.0.1:{}", WEB_PORT)
    };
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(_) => {
            open_standalone_app_window(&base_dir, &state.mgr).await;
            return;
        }
    };

    open_standalone_app_window(&base_dir, &state.mgr).await;

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}

async fn open_standalone_app_window(base_dir: &PathBuf, mgr: &Arc<RwLock<BrowserManager>>) {
    let url = format!("http://127.0.0.1:{}", WEB_PORT);
    let ui_profile = base_dir.join("profiles").join("_manager_ui");
    let _ = std::fs::create_dir_all(&ui_profile);
    let browser = mgr.read().await.find_browser_exe();
    if let Ok(browser) = browser {
        let _ = std::process::Command::new(browser)
            .args([
                &format!("--app={}", url),
                "--window-size=1240,780",
                &format!("--user-data-dir={}", ui_profile.to_string_lossy()),
                "--disable-extensions",
                "--disable-sync",
                "--no-first-run",
                "--no-default-browser-check",
            ])
            .spawn();
    } else {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .spawn();
    }
}
