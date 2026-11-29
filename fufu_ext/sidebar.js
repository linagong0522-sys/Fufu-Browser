// sidebar.js -- 每個遊戲小視窗右邊框的「滿配雷電掛件欄 v4.0（精簡無死碼＋安全驗證＋雙模式零誤差）」
// 點擊 🔴錄製 / 🤖腳本 / 🔗同步 會像雷電模擬器一樣，在遊戲小視窗旁邊彈出寬敞獨立工具窗 (480x620)！
(() => {
  if (window !== window.top) return;
  if (document.getElementById('__fufu_dock_host')) return;

  const DOCK_W = 44;

  let myIdx = parseInt(localStorage.getItem('__fufu_idx') || '0', 10);
  let myWan = parseInt(localStorage.getItem('__fufu_wan') || '0', 10);
  if (!myIdx && location.hash.includes('fufu_idx=')) {
    const m = location.hash.match(/fufu_idx=(\d+)/);
    if (m) { myIdx = parseInt(m[1], 10); localStorage.setItem('__fufu_idx', String(myIdx)); }
    const w = location.hash.match(/fufu_wan=(\d+)/);
    if (w) { myWan = parseInt(w[1], 10); localStorage.setItem('__fufu_wan', String(myWan)); }
  }
  // 通用化：只有由 Fufu 啟動（帶 fufu_idx 或 localStorage 記憶）的頁面才顯示掛件欄，
  // 不再依賴特定遊戲網域，也不會在使用者的一般瀏覽頁面亂插 UI。
  if (!myIdx) return;

  const layoutStyle = document.createElement('style');
  layoutStyle.id = '__fufu_layout_style';
  const applyLayoutCss = (mode) => {
    const isLd = (mode !== 'full');
    layoutStyle.textContent = isLd ? `
      html, body {
        margin: 0 !important; padding: 0 !important; overflow: hidden !important; background: #0d1117 !important;
      }
      body > iframe {
        position: fixed !important; left: 0 !important; top: 12.5vh !important;
        width: calc(100vw - ${DOCK_W}px) !important; height: 87.5vh !important; border: none !important;
      }
      body > *:not(#__fufu_dock_host):not(script):not(style) {
        max-width: calc(100vw - ${DOCK_W}px) !important;
      }
    ` : `
      html, body {
        margin: 0 !important; padding: 0 !important; overflow: hidden !important; background: #0d1117 !important;
      }
      body > iframe {
        position: fixed !important; left: 0 !important; top: 0 !important;
        width: calc(100vw - ${DOCK_W}px) !important; height: 100vh !important; border: none !important;
      }
      body > *:not(#__fufu_dock_host):not(script):not(style) {
        max-width: calc(100vw - ${DOCK_W}px) !important;
      }
    `;
  };
  let curLayoutMode = localStorage.getItem('__fufu_layout_mode') || 'ld_1to1';
  applyLayoutCss(curLayoutMode);
  (document.head || document.documentElement).appendChild(layoutStyle);

  if (myIdx > 0) {
    const tag = `[#${String(myIdx).padStart(3, '0')} IP${myWan}]`;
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

    <div class="ld-topbar ${curLayoutMode === 'full' ? 'hide' : ''}" id="ldTopbar" title="標準 9:16 比例頂部列（12.5% 高度，讓 .record 免換算直接準！）">
      <span class="ld-pill">🦊 #${String(myIdx || 0).padStart(3, '0')} · IP${myWan} · 📺9:16</span>
      <button class="ld-tbtn" id="tbBack" title="返回">⬅</button>
      <button class="ld-tbtn" id="tbReload" title="重整">↻</button>
    </div>
    <div class="dock">
      <div class="id-tag" id="idTag">#${String(myIdx || 0).padStart(3, '0')}<br>IP${myWan}</div>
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

  function fufuApi(path, body) {
    return new Promise((resolve) => {
      chrome.runtime.sendMessage({ kind: 'fufu_api', path, body }, (resp) => {
        if (chrome.runtime.lastError || !resp || !resp.ok) {
          resolve({ ok: false, error: (resp && resp.error) || '無法連線芙芙核心(19888)' });
        } else {
          resolve(resp.data);
        }
      });
    });
  }

  const mToast = shadow.getElementById('mToast');
  function showToast(msg) {
    mToast.textContent = msg;
    mToast.style.display = 'block';
    clearTimeout(mToast._tm);
    mToast._tm = setTimeout(() => { mToast.style.display = 'none'; }, 2600);
  }

  let isRecording = false;
  let syncCountCache = 0;
  let curFps = 10;
  let activeToolPanel = 'sync';

  const btnTools = shadow.getElementById('btnTools');
  const badgeTools = shadow.getElementById('badgeTools');
  const fpsLbl = shadow.getElementById('fpsLbl');
  const ldTopbar = shadow.getElementById('ldTopbar');

  let dockWin = null;
  function openFloatingDock(panel) {
    if (!myIdx) return showToast('請從芙芙多開器啟動');
    const popW = 480;
    const popH = 620;
    const availW = (window.screen && window.screen.availWidth) || 1920;
    const availH = (window.screen && window.screen.availHeight) || 1040;
    let left = Math.round(window.screenX + window.outerWidth + 6);
    if (left + popW > availW) left = Math.max(8, Math.round(window.screenX - popW - 6));
    let top = Math.max(8, Math.min(availH - popH - 8, Math.round(window.screenY)));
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
    if (!dockWin) {
      showToast('⚠️ 彈出工具視窗被攔截，請確認啟動參數含 --disable-popup-blocking');
    } else {
      try { dockWin.focus(); } catch (e) {}
    }
  }

  btnTools.onclick = (e) => { if (!e.isTrusted) return; openFloatingDock(activeToolPanel); };

  // ⚡ 循環鎖幀
  const fpsCycle = [10, 5, 15, 30, 60];
  shadow.getElementById('btnFps').onclick = async (e) => {
    if (!e.isTrusted) return;
    const pos = fpsCycle.indexOf(curFps);
    curFps = fpsCycle[(pos + 1) % fpsCycle.length];
    fpsLbl.textContent = curFps + 'F';
    if (myIdx > 0) await fufuApi('/api/fps', { ids: [myIdx], fps: curFps });
    showToast(`⚡ 已切換為 ${curFps} FPS`);
  };

  const doGoBack = async (e) => {
    if (e && !e.isTrusted) return;
    if (window.history.length > 1) {
      window.history.back();
      showToast('⬅ 返回上一頁');
    } else if (myIdx > 0) {
      await fufuApi('/api/back', { idx: myIdx });
      showToast('⬅ 已送出返回指令');
    }
  };
  shadow.getElementById('btnBack').onclick = doGoBack;
  shadow.getElementById('tbBack').onclick = doGoBack;
  shadow.getElementById('tbReload').onclick = (e) => { if (!e.isTrusted) return; location.reload(); };
  shadow.getElementById('btnReload').onclick = (e) => { if (!e.isTrusted) return; location.reload(); };
  shadow.getElementById('btnHome').onclick = (e) => { if (!e.isTrusted) return; window.open('http://127.0.0.1:19888', '_blank'); };

  const syncLayoutMode = (mode) => {
    const m = (mode === 'full') ? 'full' : 'ld_1to1';
    if (m !== curLayoutMode) {
      curLayoutMode = m;
      localStorage.setItem('__fufu_layout_mode', m);
      applyLayoutCss(m);
      if (ldTopbar) ldTopbar.classList.toggle('hide', m === 'full');
    }
  };

  window.addEventListener('keydown', (e) => {
    if (e.altKey && e.key === 'ArrowLeft') {
      e.preventDefault();
      doGoBack();
    }
  });

  // 定期同步本台獨立彈窗狀態（整合於單一工具鍵徽章：紅=錄製中 / 綠=1控N / 紫=腳本跑中）
  const pollStatus = async () => {
    if (!myIdx) return;
    const st = await fufuApi(`/api/dock/status/${myIdx}`);
    if (!st || st.ok === false) return;
    isRecording = !!st.rec_recording;
    syncCountCache = st.sync_count || 0;
    const botRunning = !!st.bot_running;
    btnTools.classList.toggle('rec-on', isRecording);
    badgeTools.classList.remove('rec', 'bot', 'show');
    if (isRecording) {
      activeToolPanel = 'rec';
      badgeTools.textContent = String(st.rec_count || 0);
      badgeTools.classList.add('rec', 'show');
    } else if (syncCountCache > 0) {
      activeToolPanel = 'sync';
      badgeTools.textContent = `1控${syncCountCache + 1}`;
      badgeTools.classList.add('show');
    } else if (botRunning) {
      activeToolPanel = 'script';
      badgeTools.textContent = '跑';
      badgeTools.classList.add('bot', 'show');
    } else {
      activeToolPanel = 'sync';
    }
    if (st.layout_mode) syncLayoutMode(st.layout_mode);
  };
  pollStatus();
  setInterval(pollStatus, 1500);

  // 通用化：只接受「目前頁面實際嵌入的 http(s) iframe」送來的 postMessage，
  // 不再寫死特定遊戲網域，也避免任意 iframe 偽造同步點擊。
  const isTrustedGameOrigin = (origin) => {
    try {
      const o = new URL(origin);
      if (o.protocol !== 'http:' && o.protocol !== 'https:') return false;
      return Array.from(document.querySelectorAll('iframe')).some((f) => {
        try {
          if (!f.src || f.src === 'about:blank') return false;
          return new URL(f.src, location.href).origin === o.origin;
        } catch (e) {
          return false;
        }
      });
    } catch (e) {
      return false;
    }
  };

  // 監聽內層遊戲 iframe 點擊/滑動：
  // - 同步點擊 (sync_map)：僅當 syncCountCache > 0 才發送，且轉換為目標頁面比例 toPageFy
  // - AI 語意錄製 (/api/rec/event)：一律傳遞純遊戲 iframe 比例 (e.data.fx, e.data.fy)，徹底消除 ld_1to1 12.5% 錯位！
  const toPageFy = (fy) => (curLayoutMode === 'ld_1to1') ? (0.125 + fy * 0.875) : fy;
  window.addEventListener('message', async (e) => {
    if (!e.data || e.source === window || !isTrustedGameOrigin(e.origin)) return;
    if (e.data.type === '__fufu_sync_tap') {
      if (myIdx > 0 && syncCountCache > 0) {
        fufuApi('/api/sync/tap', { idx: myIdx, fx: e.data.fx, fy: toPageFy(e.data.fy) });
      }
      if (isRecording && myIdx > 0) {
        const r = await fufuApi('/api/rec/event', { idx: myIdx, kind: 'tap', fx: e.data.fx, fy: e.data.fy });
        if (r && r.recorded) {
          badgeTools.textContent = String(r.count);
          badgeTools.classList.add('rec', 'show');
          const label = r.step.node_name || r.step.node_text || `${e.data.fx.toFixed(2)},${e.data.fy.toFixed(2)}`;
          showToast(`🔴 已錄第 ${r.count} 步：${label}`);
        }
      }
    } else if (e.data.type === '__fufu_sync_swipe') {
      if (myIdx > 0 && syncCountCache > 0) {
        fufuApi('/api/sync/swipe', {
          idx: myIdx,
          fx1: e.data.fx1, fy1: toPageFy(e.data.fy1), fx2: e.data.fx2, fy2: toPageFy(e.data.fy2)
        });
      }
      if (isRecording && myIdx > 0) {
        const r = await fufuApi('/api/rec/event', {
          idx: myIdx, kind: 'swipe',
          fx1: e.data.fx1, fy1: e.data.fy1, fx2: e.data.fx2, fy2: e.data.fy2
        });
        if (r && r.recorded) {
          badgeTools.textContent = String(r.count);
          badgeTools.classList.add('rec', 'show');
          showToast(`🔴 已錄第 ${r.count} 步：滑動`);
        }
      }
    }
  });
})();
