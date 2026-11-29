//! cdp_inject.rs —— 🦊 芙芙多開器 v4.0「無擴充」CDP 注入模組
//!
//! 目標：完全取代 `fufu_ext`（inject.js / sidebar.js / background.js）擴充，
//! 改由 Rust 核心透過 CDP 直接注入腳本，並以 `Runtime.addBinding` 建立
//! 「網頁 → Rust」的單向呼叫通道、以 `Runtime.evaluate` 回傳結果。
//!
//! 設計重點：
//! 1. 防休眠＋鎖幀（`build_keepalive_js`）必須跑在 **主世界 (main world)**，
//!    因為要覆寫遊戲本身看得到的 `document.hidden` 與 `cc.game`。
//! 2. 觸控橋（`build_touch_bridge_js`）與右側掛件欄（`build_sidebar_overlay_js`）
//!    跑在 **隔離世界 `ISOLATED_WORLD`**，Binding 也只綁在這個世界
//!    （`Runtime.addBinding { executionContextName }`），
//!    遊戲頁面或第三方腳本**看不到也呼叫不到** `__fufuCallApi`，比舊版擴充更安全。
//! 3. Rust 端仍須以 `is_allowed_api_path` 白名單二次把關（等同舊 background.js）。
//!
//! 本模組只使用 `std` 與 `serde_json`，不含任何 I/O，方便單元測試。

use serde_json::{json, Value};

/// 觸控橋與掛件欄所在的隔離世界名稱（Binding 只暴露在此世界）
pub const ISOLATED_WORLD: &str = "__fufu_world";
/// 遊戲 iframe 點擊 / 滑動回報用的 Binding 名稱
pub const BINDING_REPORT_EVENT: &str = "__fufuReportEvent";
/// 掛件欄呼叫 Rust API 用的 Binding 名稱
pub const BINDING_CALL_API: &str = "__fufuCallApi";

/// 掛件欄允許呼叫的 API 路徑白名單（與舊版 background.js 完全一致）
pub const SIDEBAR_ALLOWED_PREFIXES: &[&str] = &[
    "/api/dock/status/",
    "/api/sync/tap",
    "/api/sync/swipe",
    "/api/rec/event",
    "/api/shot/save",
    "/api/fps",
    "/api/back",
    "/api/migrate",
];

/// 判斷掛件欄送來的 API 路徑是否在白名單內（拒絕 `..`、完整網址與白名單外端點）
pub fn is_allowed_api_path(path: &str) -> bool {
    if !path.starts_with("/api/") || path.contains("..") || path.contains("://") {
        return false;
    }
    if path.chars().any(|c| c.is_control() || c == '\\' || c == ' ') {
        return false;
    }
    SIDEBAR_ALLOWED_PREFIXES
        .iter()
        .any(|pre| path == *pre || path.starts_with(pre))
}

/// 版面模式正規化：只接受 `full` 與 `ld_1to1`（其餘一律視為 `ld_1to1`）
pub fn normalize_layout_mode(mode: &str) -> &'static str {
    if mode.trim() == "full" {
        "full"
    } else {
        "ld_1to1"
    }
}

/// 把「純遊戲 iframe 比例 fy」換算成「整個頁面比例」：
/// 雷電 1:1 模式頂部保留 12.5% 假網址列，遊戲 iframe 佔下方 87.5%。
#[allow(dead_code)]
pub fn to_page_fy(layout_mode: &str, fy: f64) -> f64 {
    let fy = clamp01(fy);
    if normalize_layout_mode(layout_mode) == "ld_1to1" {
        0.125 + fy * 0.875
    } else {
        fy
    }
}

fn clamp01(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 把任意字串安全轉成 JS 字串字面值（含引號；額外跳脫 U+2028/U+2029 與 `</`）
fn js_str(s: &str) -> String {
    let raw = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    escape_js_specials(&raw)
}

/// 把 JSON 值安全轉成可直接嵌入 JS 的字面值
fn js_value(v: &Value) -> String {
    let raw = serde_json::to_string(v).unwrap_or_else(|_| "null".to_string());
    escape_js_specials(&raw)
}

fn escape_js_specials(raw: &str) -> String {
    raw.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace("</", "<\\/")
}

// ───────────────────────────── 1. 防休眠＋鎖幀（主世界） ─────────────────────────────

const KEEPALIVE_TEMPLATE: &str = r###"(() => {
  // 🦊 芙芙 v4.0 防休眠＋鎖幀（主世界，CDP 注入，免擴充）
  if (window.__fufuKeepaliveInstalled) return;
  window.__fufuKeepaliveInstalled = true;

  // 1. 鎖死前景可見狀態，避免遊戲心跳因背景而中斷
  try {
    const def = (obj, key, val) => Object.defineProperty(obj, key, { get: () => val, configurable: true });
    def(document, 'hidden', false);
    def(document, 'webkitHidden', false);
    def(document, 'visibilityState', 'visible');
    def(document, 'webkitVisibilityState', 'visible');
  } catch (e) {}

  // 2. requestAnimationFrame 背景持續驅動（零 60Hz 空轉暗樁！）：
  //    只在真正有 rAF 排隊且原生 rAF 超過 260ms 沒回應（視窗被遮蔽/最小化遭節流）時才依目標幀率補打，
  //    絕不主動每幀遞迴 nativeRaf，徹底讓 25 台背景 2 FPS 省電降溫生效！
  window.__fufuTargetFps = Math.max(1, Math.min(60, Number(__FUFU_DEFAULT_FPS__) || 10));
  let rafDriver = null;
  try {
    const nativeRaf = window.requestAnimationFrame.bind(window);
    const nativeCaf = window.cancelAnimationFrame.bind(window);
    const pending = new Map();
    let seq = 0;
    let lastNativeTick = performance.now();

    window.requestAnimationFrame = function (cb) {
      const id = ++seq;
      const nid = nativeRaf((ts) => {
        lastNativeTick = performance.now();
        if (pending.delete(id)) cb(ts);
      });
      pending.set(id, { cb, nid });
      return id;
    };
    window.cancelAnimationFrame = function (id) {
      const p = pending.get(id);
      if (p) {
        pending.delete(id);
        try { nativeCaf(p.nid); } catch (e) {}
      }
    };

    rafDriver = () => {
      if (pending.size === 0 || performance.now() - lastNativeTick < 260) return;
      const now = performance.now();
      const list = Array.from(pending.values());
      pending.clear();
      for (const p of list) {
        try { nativeCaf(p.nid); } catch (e) {}
        try { p.cb(now); } catch (e) {}
      }
    };
  } catch (e) {}

  let driverTimer = null;
  const restartDriver = () => {
    if (driverTimer) clearInterval(driverTimer);
    if (rafDriver) driverTimer = setInterval(rafDriver, Math.round(1000 / window.__fufuTargetFps));
  };

  // 4. 引擎級動態鎖幀：Rust 透過 Runtime.evaluate 呼叫 window.__fufuSetFps(fps)
  const applyEngineFps = () => {
    try {
      if (window.cc && window.cc.game && typeof window.cc.game.setFrameRate === 'function') {
        const cur = (typeof window.cc.game.getFrameRate === 'function') ? window.cc.game.getFrameRate() : -1;
        if (cur !== window.__fufuTargetFps) window.cc.game.setFrameRate(window.__fufuTargetFps);
      }
    } catch (e) {}
  };
  window.__fufuSetFps = (fps) => {
    window.__fufuTargetFps = Math.max(1, Math.min(60, Number(fps) || 10));
    applyEngineFps();
    restartDriver();
    return window.__fufuTargetFps;
  };
  restartDriver();
  setInterval(applyEngineFps, 3000);

  // 5. 主世界滑鼠轉觸控橋（必須跑在主世界，Cocos Creator 才能 100% 穩定接收 TouchEvent！）
  if (!window.__fufuMouseToTouch) {
    window.__fufuMouseToTouch = true;
    let down = false;
    const makeTouch = (target, e) => new Touch({
      identifier: 1, target,
      clientX: e.clientX, clientY: e.clientY,
      pageX: e.pageX, pageY: e.pageY,
      screenX: e.screenX, screenY: e.screenY,
      radiusX: 12, radiusY: 12, force: 1
    });
    const fire = (type, e) => {
      const cvs = document.querySelector('canvas');
      if (!cvs) return;
      const t = makeTouch(cvs, e);
      const active = (type === 'touchend') ? [] : [t];
      cvs.dispatchEvent(new TouchEvent(type, {
        bubbles: true, cancelable: true, view: window,
        touches: active, targetTouches: active, changedTouches: [t]
      }));
    };
    let lastEvt = null;
    const finishTouch = (e) => {
      if (!down) return;
      down = false;
      fire('touchend', e || lastEvt);
      lastEvt = null;
    };
    document.addEventListener('mousedown', (e) => {
      if (e.button !== 0 || !e.isTrusted) return;
      const tag = (e.target && e.target.tagName) || '';
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'BUTTON' || tag === 'A') return;
      if (!document.querySelector('canvas')) return;
      down = true;
      lastEvt = e;
      fire('touchstart', e);
    }, true);
    document.addEventListener('mousemove', (e) => {
      if (!down) return;
      // 拖出視窗外放手時若漏收 mouseup，憑 e.buttons 歸零立即自動收尾，徹底杜絕黏滯拖曳！
      if ((e.buttons & 1) === 0) { finishTouch(e); return; }
      lastEvt = e;
      fire('touchmove', e);
    }, true);
    window.addEventListener('mouseup', (e) => finishTouch(e), true);
    window.addEventListener('blur', () => { if (down && lastEvt) finishTouch(lastEvt); }, true);
  }
})();
"###;

/// 產生「防休眠＋rAF 背景驅動＋鎖幀」腳本（主世界）。
///
/// 注入方式：`Page.addScriptToEvaluateOnNewDocument { source, runImmediately: true }`
/// （**不要**帶 `worldName`）。動態改幀率請用 [`build_set_fps_js`]。
pub fn build_keepalive_js(default_fps: u16) -> String {
    let fps = default_fps.clamp(1, 60);
    KEEPALIVE_TEMPLATE.replace("__FUFU_DEFAULT_FPS__", &fps.to_string())
}

/// 產生動態改幀率的單行 JS（在主世界 `Runtime.evaluate` 執行）
pub fn build_set_fps_js(fps: u16) -> String {
    let fps = fps.clamp(1, 60);
    format!(
        "(typeof window.__fufuSetFps === 'function') ? window.__fufuSetFps({fps}) : (window.__fufuTargetFps = {fps})"
    )
}

// ───────────────────────────── 2. 觸控橋（隔離世界） ─────────────────────────────

const TOUCH_BRIDGE_TEMPLATE: &str = r###"(() => {
  // 🦊 芙芙 v4.0 滑鼠轉觸控橋（隔離世界，CDP Binding 直報 Rust，完全免擴充）
  if (window.__fufuTouchBridge) return;
  window.__fufuTouchBridge = true;

  const BINDING = '__FUFU_BINDING_REPORT__';
  const report = (obj) => {
    try {
      const fn = window[BINDING];
      if (typeof fn === 'function') fn(JSON.stringify(obj));
    } catch (e) {}
  };

  let down = false;
  let startPt = null;
  let startTs = 0;
  let lastSampleTs = 0;
  let lastSamplePt = null;
  let path = [];
  const toRatio = (e, clamp) => {
    const w = window.innerWidth || 366;
    const h = window.innerHeight || 583;
    let fx = e.clientX / w;
    let fy = e.clientY / h;
    if (clamp) {
      fx = Math.max(0, Math.min(1, fx));
      fy = Math.max(0, Math.min(1, fy));
    } else {
      fx = Math.max(-4, Math.min(5, fx));
      fy = Math.max(-4, Math.min(5, fy));
    }
    return { fx, fy, cx: e.clientX, cy: e.clientY };
  };

  // 注意：實際觸控事件已由主世界 __fufuMouseToTouch 派發，此處隔離世界只負責回報同步與錄製，絕不重複觸發點擊！
  document.addEventListener('mousedown', (e) => {
    if (e.button !== 0 || !e.isTrusted) return;
    const tag = (e.target && e.target.tagName) || '';
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'BUTTON' || tag === 'A') return;
    if (!document.querySelector('canvas')) return;
    down = true;
    startTs = Date.now();
    lastSampleTs = startTs;
    startPt = toRatio(e, true);
    lastSamplePt = startPt;
    path = [[0, Math.round(startPt.fx * 10000) / 10000, Math.round(startPt.fy * 10000) / 10000]];
  }, true);

  const finishBridge = (e) => {
    if (!down) return;
    down = false;
    if (startPt && e && e.isTrusted) {
      const now = Date.now();
      const dur = Math.max(30, now - startTs);
      const endPt = toRatio(e, true);
      const endRaw = toRatio(e, false);
      const dist = Math.hypot(endPt.cx - startPt.cx, endPt.cy - startPt.cy);
      const base = { host: location.hostname, top: window === window.top, ts: now, dur };
      if (dist < 12) {
        report(Object.assign({ type: 'tap', fx: endPt.fx, fy: endPt.fy }, base));
      } else {
        if (path.length < 200) {
          path.push([dur, Math.round(endRaw.fx * 10000) / 10000, Math.round(endRaw.fy * 10000) / 10000]);
        }
        report(Object.assign({
          type: 'swipe', fx1: startPt.fx, fy1: startPt.fy, fx2: endPt.fx, fy2: endPt.fy, path
        }, base));
      }
    }
    startPt = null;
    path = [];
  };

  document.addEventListener('mousemove', (e) => {
    if (!down || !e.isTrusted) return;
    if ((e.buttons & 1) === 0) { finishBridge(e); return; }
    if (path.length >= 196) return;
    const now = Date.now();
    const p = toRatio(e, false);
    const dist = lastSamplePt ? Math.hypot(p.cx - lastSamplePt.cx, p.cy - lastSamplePt.cy) : 99;
    if ((now - lastSampleTs >= 25 && dist >= 3) || dist >= 10) {
      lastSampleTs = now;
      lastSamplePt = p;
      path.push([now - startTs, Math.round(p.fx * 10000) / 10000, Math.round(p.fy * 10000) / 10000]);
    }
  }, true);

  window.addEventListener('mouseup', finishBridge, true);
  window.addEventListener('blur', () => { down = false; startPt = null; path = []; }, true);
})();
"###;

/// 產生「滑鼠轉觸控＋點擊/滑動直報 Rust」腳本（隔離世界）。
///
/// 回報格式（`window.__fufuReportEvent(jsonStr)`）：
/// - `{"type":"tap","fx":0.5,"fy":0.3,"host":"...","top":false,"ts":...}`
/// - `{"type":"swipe","fx1":..,"fy1":..,"fx2":..,"fy2":..,"host":"...","top":false,"ts":...}`
///
/// 座標為「該 frame 自身視窗」比例；Rust 端以 [`to_page_fy`] 換算成頁面比例做同步。
pub fn build_touch_bridge_js() -> String {
    TOUCH_BRIDGE_TEMPLATE.replace("__FUFU_BINDING_REPORT__", BINDING_REPORT_EVENT)
}

// ───────────────────────────── 3. 右側 44px 掛件欄（隔離世界） ─────────────────────────────

const SIDEBAR_TEMPLATE: &str = r###"(() => {
  // 🦊 芙芙 v4.0 右側 44px 掛件欄（純 CDP Binding 版，完全免擴充）
  // 通用化：不再檢查特定網域；cdp_worker 只會在頂層 page 注入此腳本。
  if (window !== window.top) return;
  if (window.__fufuSidebarInstalled) return;
  window.__fufuSidebarInstalled = true;

  const DOCK_W = 44;
  const API_BINDING = '__FUFU_BINDING_API__';
  const myIdx = Number(__FUFU_IDX__) || 0;
  const myWan = Number(__FUFU_WAN__) || 0;
  let curLayoutMode = __FUFU_LAYOUT__;
  const pad3 = (n) => String(n || 0).padStart(3, '0');

  // ── Binding 版 API 呼叫：送出 {id,path,method,body,src}，Rust 以 __fufuApiResolve(id, ok, data) 回覆 ──
  const pending = new Map();
  let reqSeq = 0;
  window.__fufuApiResolve = (id, ok, data) => {
    const p = pending.get(id);
    if (!p) return false;
    pending.delete(id);
    clearTimeout(p.tm);
    if (ok) p.resolve(data);
    else p.resolve({ ok: false, error: (data && data.error) || String(data || '芙芙核心回應失敗') });
    return true;
  };
  function fufuApi(path, body) {
    return new Promise((resolve) => {
      const fn = window[API_BINDING];
      if (typeof fn !== 'function') {
        resolve({ ok: false, error: '芙芙核心 CDP Binding 尚未就緒' });
        return;
      }
      const id = ++reqSeq;
      const tm = setTimeout(() => {
        if (pending.delete(id)) resolve({ ok: false, error: '芙芙核心回應逾時' });
      }, 12000);
      pending.set(id, { resolve, tm });
      try {
        fn(JSON.stringify({
          id, path, src: 'sidebar',
          method: body === undefined ? 'GET' : 'POST',
          body: body === undefined ? null : body
        }));
      } catch (e) {
        pending.delete(id);
        clearTimeout(tm);
        resolve({ ok: false, error: String(e) });
      }
    });
  }

  const boot = () => {
    if (document.getElementById('__fufu_dock_host')) return;
    try {
      if (myIdx > 0) localStorage.setItem('__fufu_idx', String(myIdx));
      if (myWan > 0) localStorage.setItem('__fufu_wan', String(myWan));
      localStorage.setItem('__fufu_layout_mode', curLayoutMode);
    } catch (e) {}

    // ── 版面 CSS（雷電 1:1：頂部 12.5% 假網址列＋右側 44px 掛件欄） ──
    const layoutStyle = document.createElement('style');
    layoutStyle.id = '__fufu_layout_style';
    const applyLayoutCss = (mode) => {
      const top = (mode === 'full') ? '0' : '12.5vh';
      const h = (mode === 'full') ? '100vh' : '87.5vh';
      layoutStyle.textContent = `
        html, body {
          margin: 0 !important; padding: 0 !important; overflow: hidden !important; background: #0d1117 !important;
        }
        body > iframe {
          position: fixed !important; left: 0 !important; top: ${top} !important;
          width: calc(100vw - ${DOCK_W}px) !important; height: ${h} !important; border: none !important;
        }
        body > *:not(#__fufu_dock_host):not(script):not(style) {
          max-width: calc(100vw - ${DOCK_W}px) !important;
        }
      `;
    };
    applyLayoutCss(curLayoutMode);
    (document.head || document.documentElement).appendChild(layoutStyle);

    if (myIdx > 0) {
      const tag = `[#${pad3(myIdx)} IP${myWan}]`;
      const keepTitle = () => {
        if (!document.title.startsWith(tag)) document.title = `${tag} ${document.title || "Fufu"}`;
      };
      keepTitle();
      setInterval(keepTitle, 2500);
    }

    // 精準清除純追蹤廣告隱藏 iframe（每台釋放 ~45MB OOPIF renderer，100% 不碰遊戲與紅包！）
    const purgeTrackerIframes = () => {
      try {
        document.querySelectorAll('iframe').forEach((f) => {
          const s = (f.getAttribute('src') || '').toLowerCase();
          if (s.includes('doubleclick.net') || s.includes('googletagmanager.com') || s.includes('google-analytics.com')) {
            f.remove();
          }
        });
      } catch (e) {}
    };
    purgeTrackerIframes();
    setTimeout(purgeTrackerIframes, 2000);
    try {
      new MutationObserver(purgeTrackerIframes).observe(document.documentElement, { childList: true, subtree: true });
    } catch (e) {}

    const host = document.createElement('div');
    host.id = '__fufu_dock_host';
    host.style.cssText = 'position:fixed;top:0;right:0;bottom:0;z-index:2147483647;pointer-events:none;';
    document.documentElement.appendChild(host);
    const shadow = host.attachShadow({ mode: 'closed' });

    shadow.innerHTML = `
      <style>
        * { box-sizing: border-box; font-family: "Segoe UI", "Microsoft JhengHei", sans-serif; }
        .ld-topbar {
          position: fixed; top: 0; left: 0; width: calc(100vw - ${DOCK_W}px); height: 12.5vh;
          background: linear-gradient(180deg, #161e2e 0%, #101622 100%);
          border-bottom: 1px solid #26344b; padding: 0 6px;
          display: flex; align-items: center; justify-content: space-between; gap: 4px;
          pointer-events: auto; user-select: none; color: #cbd5e1; font-size: 10.5px; overflow: hidden;
          transform: translateZ(0); backface-visibility: hidden;
        }
        .ld-topbar.hide { display: none; }
        .ld-pill {
          background: #1e293b; border: 1px solid #334155; border-radius: 999px;
          padding: 2px 7px; color: #7dd3fc; font-weight: 700; white-space: nowrap;
          overflow: hidden; text-overflow: ellipsis; flex: 1; font-size: 10px;
        }
        .ld-tbtn {
          background: #1e293b; border: 1px solid #334155; color: #e2e8f0; border-radius: 5px;
          padding: 2px 5px; font-size: 10px; cursor: pointer; flex-shrink: 0;
        }
        .ld-tbtn:hover { border-color: #38bdf8; color: #fff; }
        .dock {
          position: fixed; top: 0; right: 0; width: ${DOCK_W}px; height: 100vh;
          background: #121824; border-left: 1px solid #2b3850;
          display: flex; flex-direction: column; align-items: center; padding: 5px 2px; gap: 5px;
          pointer-events: auto; user-select: none; color: #e6edf3; overflow-y: auto;
          transform: translateZ(0); backface-visibility: hidden; will-change: transform;
        }
        .dock::-webkit-scrollbar { width: 0; }
        .id-tag {
          font-size: 10px; font-weight: 700; color: #38bdf8; text-align: center; line-height: 1.2;
          background: #1b2538; border: 1px solid #2e405e; border-radius: 6px; padding: 3px 2px; width: 38px;
        }
        .btn {
          width: 38px; height: 39px; border-radius: 8px; border: 1px solid transparent;
          background: #1b2434; color: #e6edf3; cursor: pointer; padding: 0;
          display: flex; flex-direction: column; align-items: center; justify-content: center;
          font-size: 14px; gap: 1px; position: relative; transition: .12s; flex-shrink: 0;
        }
        .btn:hover { border-color: #38bdf8; background: #23314a; }
        .btn.rec-on { background: #7f1d1d; border-color: #ef4444; animation: pulse 1.2s infinite; }
        @keyframes pulse { 0%,100% { box-shadow: 0 0 0 0 rgba(239,68,68,.6); } 50% { box-shadow: 0 0 8px 2px rgba(239,68,68,.9); } }
        .btn .lbl { font-size: 9px; color: #94a3b8; }
        .btn.rec-on .lbl { color: #fff; }
        .badge {
          position: absolute; top: -3px; right: -3px; font-size: 9px; padding: 1px 3px; border-radius: 999px;
          background: #22c55e; color: #052e16; font-weight: 700; display: none;
        }
        .badge.show { display: block; }
        .badge.bot { background: #a855f7; color: #fff; }
        .badge.rec { background: #ef4444; color: #fff; }
        .mini-toast {
          position: fixed; bottom: 6px; right: ${DOCK_W + 6}px; background: rgba(15,23,42,.95);
          border: 1px solid #38bdf8; color: #fff; padding: 4px 8px; border-radius: 6px;
          font-size: 10.5px; display: none; pointer-events: none;
        }
      </style>
      <div class="ld-topbar ${curLayoutMode === 'full' ? 'hide' : ''}" id="ldTopbar" title="標準 9:16 比例頂部列（12.5% 高度）">
        <span class="ld-pill">🦊 #${pad3(myIdx)} · IP${myWan} · 📺9:16</span>
        <button class="ld-tbtn" id="tbBack" title="返回">⬅</button>
        <button class="ld-tbtn" id="tbReload" title="重整">↻</button>
      </div>
      <div class="dock">
        <div class="id-tag" id="idTag">#${pad3(myIdx)}<br>IP${myWan}</div>
        <button class="btn" id="btnTools" title="開啟工具視窗（同步 / 腳本 / 錄製）">
          <span>🧰</span><span class="lbl">工具</span>
          <span class="badge" id="badgeTools"></span>
        </button>
        <button class="btn" id="btnFps" title="循環切換鎖幀 (5/10/15/30/60)">
          <span>⚡</span><span class="lbl" id="fpsLbl">10F</span>
        </button>
        <button class="btn" id="btnBack" title="返回 / 上一頁（快捷鍵 Alt+←）">
          <span>⬅</span><span class="lbl">返回</span>
        </button>
        <button class="btn" id="btnReload" title="重新整理遊戲">
          <span>↻</span><span class="lbl">重整</span>
        </button>
        <button class="btn" id="btnHome" title="打開多開器主視窗">
          <span>🖥️</span><span class="lbl">多開</span>
        </button>
      </div>
      <div class="mini-toast" id="mToast"></div>
    `;

    const $ = (id) => shadow.getElementById(id);
    const mToast = $('mToast');
    function showToast(msg) {
      mToast.textContent = String(msg);
      mToast.style.display = 'block';
      clearTimeout(mToast._tm);
      mToast._tm = setTimeout(() => { mToast.style.display = 'none'; }, 2600);
    }
    // 供 Rust 主動推播提示（例如錄製到第 N 步）：Runtime.evaluate 於本隔離世界呼叫
    window.__fufuSidebarToast = (msg) => { showToast(msg); return true; };

    let curFps = 10;
    let activeToolPanel = 'sync';
    const btnTools = $('btnTools');
    const badgeTools = $('badgeTools');
    const fpsLbl = $('fpsLbl');
    const ldTopbar = $('ldTopbar');

    let dockWin = null;
    function openFloatingDock(panel) {
      if (!myIdx) return showToast('請從芙芙多開器啟動');
      const popW = 480;
      const popH = 620;
      const availW = (window.screen && window.screen.availWidth) || 1920;
      const availH = (window.screen && window.screen.availHeight) || 1040;
      let left = Math.round(window.screenX + window.outerWidth + 6);
      if (left + popW > availW) left = Math.max(8, Math.round(window.screenX - popW - 6));
      const top = Math.max(8, Math.min(availH - popH - 8, Math.round(window.screenY)));
      const url = `http://127.0.0.1:19888/dock?idx=${myIdx}&panel=${panel}#panel=${panel}`;
      const features = `popup=yes,width=${popW},height=${popH},left=${left},top=${top},resizable=yes,scrollbars=yes`;
      try {
        if (dockWin && !dockWin.closed) {
          dockWin.location.href = url;
          dockWin.focus();
          return;
        }
      } catch (e) {}
      dockWin = window.open(url, `fufu_dock_${myIdx}`, features);
      if (!dockWin) showToast('⚠️ 彈出工具視窗被攔截，請確認啟動參數含 --disable-popup-blocking');
      else { try { dockWin.focus(); } catch (e) {} }
    }

    btnTools.onclick = () => openFloatingDock(activeToolPanel);

    // ⚡ 循環鎖幀（Rust 收到 /api/fps 後於主世界呼叫 window.__fufuSetFps）
    const fpsCycle = [10, 5, 15, 30, 60];
    $('btnFps').onclick = async () => {
      const pos = fpsCycle.indexOf(curFps);
      curFps = fpsCycle[(pos + 1) % fpsCycle.length];
      fpsLbl.textContent = curFps + 'F';
      if (myIdx > 0) await fufuApi('/api/fps', { ids: [myIdx], fps: curFps });
      showToast(`⚡ 已切換為 ${curFps} FPS`);
    };

    const doGoBack = async () => {
      if (window.history.length > 1) {
        window.history.back();
        showToast('⬅ 返回上一頁');
      } else if (myIdx > 0) {
        await fufuApi('/api/back', { idx: myIdx });
        showToast('⬅ 已送出返回指令');
      }
    };
    $('btnBack').onclick = doGoBack;
    $('tbBack').onclick = doGoBack;
    $('tbReload').onclick = () => location.reload();
    $('btnReload').onclick = () => location.reload();
    $('btnHome').onclick = () => window.open('http://127.0.0.1:19888', '_blank');

    const syncLayoutMode = (mode) => {
      const m = (mode === 'full') ? 'full' : 'ld_1to1';
      if (m === curLayoutMode) return;
      curLayoutMode = m;
      try { localStorage.setItem('__fufu_layout_mode', m); } catch (e) {}
      applyLayoutCss(m);
      if (ldTopbar) ldTopbar.classList.toggle('hide', m === 'full');
    };

    window.addEventListener('keydown', (e) => {
      if (e.altKey && e.key === 'ArrowLeft') {
        e.preventDefault();
        doGoBack();
      }
    });

    // 定期同步本台狀態（僅在數值變化時才改 DOM，杜絕無謂重繪閃爍！）
    let lastStatusSig = '';
    const pollStatus = async () => {
      if (!myIdx) return;
      const st = await fufuApi(`/api/dock/status/${myIdx}`);
      if (!st || st.ok === false) return;
      const isRecording = !!st.rec_recording;
      const syncCount = st.sync_count || 0;
      const botRunning = !!st.bot_running;
      const sig = `${isRecording}|${st.rec_count || 0}|${syncCount}|${botRunning}|${st.layout_mode || ''}|${st.fps || 0}`;
      if (sig === lastStatusSig) return;
      lastStatusSig = sig;
      btnTools.classList.toggle('rec-on', isRecording);
      badgeTools.classList.remove('rec', 'bot', 'show');
      if (isRecording) {
        activeToolPanel = 'rec';
        badgeTools.textContent = String(st.rec_count || 0);
        badgeTools.classList.add('rec', 'show');
      } else if (syncCount > 0) {
        activeToolPanel = 'sync';
        badgeTools.textContent = `1控${syncCount + 1}`;
        badgeTools.classList.add('show');
      } else if (botRunning) {
        activeToolPanel = 'script';
        badgeTools.textContent = '跑';
        badgeTools.classList.add('bot', 'show');
      } else {
        activeToolPanel = 'sync';
      }
      if (st.layout_mode) syncLayoutMode(st.layout_mode);
      if (typeof st.fps === 'number' && st.fps > 0) { curFps = st.fps; fpsLbl.textContent = curFps + 'F'; }
    };
    pollStatus();
    setInterval(pollStatus, 1500);
  };

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', boot, { once: true });
  else boot();
})();
"###;

/// 產生右側 44px 掛件欄（純 CDP Binding 版，隔離世界、僅頂層 目標頁面 頁面生效）。
///
/// - `idx`/`wan`：直接由 Rust 寫死進腳本（不再依賴網址 hash）。
/// - `layout_mode`：`"full"` 或 `"ld_1to1"`（其他值一律當 `ld_1to1`）。
///
/// API 往返：
/// - 頁面 → Rust：`window.__fufuCallApi('{"id":1,"path":"/api/fps","method":"POST","body":{...},"src":"sidebar"}')`
/// - Rust → 頁面：在同一 `executionContextId` 執行 [`build_api_resolve_js`] 的輸出。
pub fn build_sidebar_overlay_js(idx: u16, wan: u16, layout_mode: &str) -> String {
    let mode = normalize_layout_mode(layout_mode);
    SIDEBAR_TEMPLATE
        .replace("__FUFU_BINDING_API__", BINDING_CALL_API)
        .replace("__FUFU_IDX__", &idx.to_string())
        .replace("__FUFU_WAN__", &wan.to_string())
        .replace("__FUFU_LAYOUT__", &js_str(mode))
}

/// 產生「回覆掛件欄 API 請求」的 JS（以 bindingCalled 的 `executionContextId` 執行 `Runtime.evaluate`）
pub fn build_api_resolve_js(req_id: u64, ok: bool, data: &Value) -> String {
    format!(
        "(typeof window.__fufuApiResolve === 'function') ? window.__fufuApiResolve({req_id}, {ok}, {}) : false",
        js_value(data)
    )
}

/// 產生「在掛件欄顯示提示」的 JS（於掛件欄所在隔離世界 context 執行）
pub fn build_sidebar_toast_js(msg: &str) -> String {
    format!(
        "(typeof window.__fufuSidebarToast === 'function') ? window.__fufuSidebarToast({}) : false",
        js_str(msg)
    )
}

// ───────────────────────────── 4. CDP 指令組裝 ─────────────────────────────

/// 產生對某個 target session 需依序送出的 CDP 指令 `(method, params)`。
///
/// - `is_top_page = true`：頂層 目標頁面 page target（注入防休眠＋觸控橋＋掛件欄）。
/// - `is_top_page = false`：OOPIF 遊戲 iframe target（只注入防休眠＋觸控橋）。
///
/// 送完後若該 session 是以 `waitForDebuggerOnStart` 附加，記得再送 `Runtime.runIfWaitingForDebugger`。
pub fn build_injection_commands(
    idx: u16,
    wan: u16,
    layout_mode: &str,
    default_fps: u16,
    is_top_page: bool,
) -> Vec<(&'static str, Value)> {
    let mut cmds: Vec<(&'static str, Value)> = vec![
        ("Page.enable", json!({})),
        ("Runtime.enable", json!({})),
        (
            "Runtime.addBinding",
            json!({ "name": BINDING_REPORT_EVENT, "executionContextName": ISOLATED_WORLD }),
        ),
        (
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": build_keepalive_js(default_fps), "runImmediately": true }),
        ),
        (
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": build_touch_bridge_js(), "worldName": ISOLATED_WORLD, "runImmediately": true }),
        ),
    ];
    if is_top_page {
        // P0-8 安全封口：僅在頂層頁註冊 __fufuCallApi，第三方遊戲 iframe 完全拿不到此 Binding！
        cmds.push((
            "Runtime.addBinding",
            json!({ "name": BINDING_CALL_API, "executionContextName": ISOLATED_WORLD }),
        ));
        cmds.push((
            "Page.addScriptToEvaluateOnNewDocument",
            json!({
                "source": build_sidebar_overlay_js(idx, wan, layout_mode),
                "worldName": ISOLATED_WORLD,
                "runImmediately": true
            }),
        ));
    }
    cmds
}

// ───────────────────────────── 5. bindingCalled 事件解析 ─────────────────────────────

/// 觸控橋回報的手勢（座標皆已夾在 0..=1）
#[derive(Debug, Clone, PartialEq)]
pub enum TouchGesture {
    Tap { fx: f64, fy: f64 },
    Swipe { fx1: f64, fy1: f64, fx2: f64, fy2: f64 },
}

/// 觸控橋事件
#[derive(Debug, Clone, PartialEq)]
pub struct TouchReport {
    pub gesture: TouchGesture,
    /// 回報 frame 的 hostname（例如 `cdn.example.com`）
    pub host: String,
    /// 是否為頂層 frame
    pub top: bool,
    /// 網頁端毫秒時間戳（用於同一次操作多 Session 去重）
    pub ts: u64,
    /// 按住／滑動持續時間（毫秒）
    pub dur_ms: u64,
    /// 完整滑動採樣軌跡點 `[(dt_ms, fx, fy)]`（供原生 `.record` 錄製 1:1 還原）
    pub path: Vec<(u64, f64, f64)>,
    pub context_id: i64,
}

/// 掛件欄 API 請求
#[derive(Debug, Clone, PartialEq)]
pub struct ApiRequest {
    pub id: u64,
    pub method: String,
    pub path: String,
    pub body: Option<Value>,
    pub src: String,
    /// 回覆時 `Runtime.evaluate` 要帶的 `contextId`
    pub context_id: i64,
}

/// 解析後的 Binding 呼叫
#[derive(Debug, Clone, PartialEq)]
pub enum BindingCall {
    Touch(TouchReport),
    Api(ApiRequest),
}

/// 解析 CDP `Runtime.bindingCalled` 事件的 `params`（`{name, payload, executionContextId}`）。
///
/// 只做格式驗證；API 路徑白名單已在此一併檢查（不在白名單直接回 Err）。
pub fn parse_binding_called(params: &Value) -> Result<BindingCall, String> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let payload = params.get("payload").and_then(Value::as_str).unwrap_or("");
    let context_id = params
        .get("executionContextId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if payload.len() > 64 * 1024 {
        return Err("Binding payload 過大".to_string());
    }
    let v: Value =
        serde_json::from_str(payload).map_err(|e| format!("Binding payload 非 JSON: {e}"))?;
    let num = |k: &str| -> Result<f64, String> {
        v.get(k)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite())
            .map(clamp01)
            .ok_or_else(|| format!("缺少數值欄位 {k}"))
    };

    match name {
        BINDING_REPORT_EVENT => {
            let gesture = match v.get("type").and_then(Value::as_str) {
                Some("tap") => TouchGesture::Tap { fx: num("fx")?, fy: num("fy")? },
                Some("swipe") => TouchGesture::Swipe {
                    fx1: num("fx1")?,
                    fy1: num("fy1")?,
                    fx2: num("fx2")?,
                    fy2: num("fy2")?,
                },
                other => return Err(format!("未知觸控事件類型: {other:?}")),
            };
            let mut path = Vec::new();
            if let Some(arr) = v.get("path").and_then(Value::as_array) {
                for item in arr.iter().take(200) {
                    if let Some(triple) = item.as_array() {
                        if triple.len() >= 3 {
                            let dt = triple[0].as_u64().unwrap_or(0).min(30_000);
                            let px = triple[1].as_f64().filter(|x| x.is_finite()).unwrap_or(0.0).clamp(-4.0, 5.0);
                            let py = triple[2].as_f64().filter(|x| x.is_finite()).unwrap_or(0.0).clamp(-4.0, 5.0);
                            path.push((dt, px, py));
                        }
                    }
                }
            }
            Ok(BindingCall::Touch(TouchReport {
                gesture,
                host: v.get("host").and_then(Value::as_str).unwrap_or("").to_string(),
                top: v.get("top").and_then(Value::as_bool).unwrap_or(false),
                ts: v.get("ts").and_then(Value::as_u64).unwrap_or(0),
                dur_ms: v.get("dur").and_then(Value::as_u64).unwrap_or(60).clamp(25, 30_000),
                path,
                context_id,
            }))
        }
        BINDING_CALL_API => {
            let id = v.get("id").and_then(Value::as_u64).ok_or("缺少請求 id")?;
            let path = v.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            if !is_allowed_api_path(&path) {
                return Err(format!("API 路徑不在掛件欄白名單內: {path}"));
            }
            let method = match v.get("method").and_then(Value::as_str) {
                Some("POST") => "POST",
                _ => "GET",
            }
            .to_string();
            let body = match v.get("body") {
                None | Some(Value::Null) => None,
                Some(b) => Some(b.clone()),
            };
            Ok(BindingCall::Api(ApiRequest {
                id,
                method,
                path,
                body,
                src: v.get("src").and_then(Value::as_str).unwrap_or("").to_string(),
                context_id,
            }))
        }
        other => Err(format!("未知 Binding: {other}")),
    }
}

// ───────────────────────────── 單元測試 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 檢查是否殘留 `__FUFU_XXX__` 形式的未替換佔位符
    fn assert_no_placeholder(js: &str) {
        let bytes = js.as_bytes();
        let mut i = 0;
        while let Some(pos) = js[i..].find("__FUFU_") {
            let start = i + pos;
            let mut j = start + 7;
            while j < bytes.len() && (bytes[j].is_ascii_uppercase() || bytes[j] == b'_' || bytes[j].is_ascii_digit()) {
                j += 1;
            }
            let token = &js[start..j];
            assert!(
                !(token.len() > 9 && token.ends_with("__")),
                "殘留未替換佔位符: {token}"
            );
            i = start + 7;
        }
    }

    /// 用 `node --check` 驗證語法；找不到 node 時印出警告並略過（CI 無 node 也不會壞）
    fn node_check(name: &str, js: &str) {
        use std::process::Command;
        let dir = std::env::temp_dir().join("fufu_cdp_inject_test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{name}_{}.js", std::process::id()));
        std::fs::write(&file, js).unwrap();
        let out = Command::new("node").arg("--check").arg(&file).output();
        match out {
            Ok(o) => {
                let _ = std::fs::remove_file(&file);
                assert!(
                    o.status.success(),
                    "node --check 失敗 ({name}):\n{}",
                    String::from_utf8_lossy(&o.stderr)
                );
            }
            Err(e) => eprintln!("⚠️ 找不到 node，略過語法檢查 ({name}): {e}"),
        }
    }

    #[test]
    fn keepalive_ok() {
        let js = build_keepalive_js(10);
        assert_no_placeholder(&js);
        assert!(js.contains("window.__fufuSetFps"));
        assert!(js.contains("Number(10)"));
        assert!(build_keepalive_js(0).contains("Number(1)"));
        assert!(build_keepalive_js(999).contains("Number(60)"));
        node_check("keepalive", &js);
        node_check("set_fps", &build_set_fps_js(30));
    }

    #[test]
    fn touch_bridge_ok() {
        let js = build_touch_bridge_js();
        assert_no_placeholder(&js);
        assert!(js.contains(BINDING_REPORT_EVENT));
        assert!(!js.contains("chrome.runtime"));
        assert!(!js.contains("postMessage"));
        node_check("touch_bridge", &js);
    }

    #[test]
    fn sidebar_ok() {
        for mode in ["ld_1to1", "full", "壞掉'\"</script>\u{2028}"] {
            let js = build_sidebar_overlay_js(7, 3, mode);
            assert_no_placeholder(&js);
            assert!(js.contains(BINDING_CALL_API));
            assert!(!js.contains("chrome.runtime"));
            assert!(js.contains("Number(7)") && js.contains("Number(3)"));
            node_check("sidebar", &js);
        }
        assert!(build_sidebar_overlay_js(1, 1, "full").contains("let curLayoutMode = \"full\";"));
        assert!(build_sidebar_overlay_js(1, 1, "xx").contains("let curLayoutMode = \"ld_1to1\";"));
    }

    #[test]
    fn helpers_ok() {
        let js = build_api_resolve_js(5, true, &json!({"ok": true, "msg": "a\u{2028}b</script>"}));
        assert!(!js.contains('\u{2028}') && !js.contains("</script>"));
        node_check("resolve", &js);
        node_check("toast", &build_sidebar_toast_js("🔴 已錄第 3 步：'x' \"y\"\n"));
        assert!((to_page_fy("ld_1to1", 0.0) - 0.125).abs() < 1e-9);
        assert!((to_page_fy("ld_1to1", 1.0) - 1.0).abs() < 1e-9);
        assert!((to_page_fy("full", 0.4) - 0.4).abs() < 1e-9);
        assert_eq!(build_injection_commands(1, 1, "ld_1to1", 10, true).len(), 7);
        assert_eq!(build_injection_commands(1, 1, "ld_1to1", 10, false).len(), 5);
    }

    #[test]
    fn whitelist_ok() {
        assert!(is_allowed_api_path("/api/dock/status/3"));
        assert!(!is_allowed_api_path("/api/account/3"));
        assert!(is_allowed_api_path("/api/fps"));
        assert!(!is_allowed_api_path("/api/shutdown"));
        assert!(!is_allowed_api_path("/api/dock/status/../shutdown"));
        assert!(!is_allowed_api_path("http://evil/api/fps"));
        assert!(!is_allowed_api_path("api/fps"));
    }

    #[test]
    fn parse_binding_ok() {
        let tap = parse_binding_called(&json!({
            "name": BINDING_REPORT_EVENT,
            "payload": "{\"type\":\"tap\",\"fx\":1.5,\"fy\":0.25,\"host\":\"cdn.example.com\",\"top\":false,\"ts\":1700000123456}",
            "executionContextId": 9
        }))
        .unwrap();
        match tap {
            BindingCall::Touch(t) => {
                assert_eq!(t.gesture, TouchGesture::Tap { fx: 1.0, fy: 0.25 });
                assert_eq!(t.ts, 1700000123456);
                assert_eq!(t.context_id, 9);
            }
            _ => panic!("應為觸控事件"),
        }
        let api = parse_binding_called(&json!({
            "name": BINDING_CALL_API,
            "payload": "{\"id\":3,\"path\":\"/api/fps\",\"method\":\"POST\",\"body\":{\"fps\":30},\"src\":\"sidebar\"}",
            "executionContextId": 4
        }))
        .unwrap();
        match api {
            BindingCall::Api(a) => {
                assert_eq!(a.id, 3);
                assert_eq!(a.method, "POST");
                assert_eq!(a.body, Some(json!({"fps": 30})));
            }
            _ => panic!("應為 API 請求"),
        }
        assert!(parse_binding_called(&json!({
            "name": BINDING_CALL_API,
            "payload": "{\"id\":1,\"path\":\"/api/shutdown\"}",
            "executionContextId": 1
        }))
        .is_err());
        assert!(parse_binding_called(&json!({"name": "x", "payload": "{}"})).is_err());
    }
}
