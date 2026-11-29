(() => {
  // 0. 在頂層記住台號與多撥線（從啟動 URL hash #fufu_idx=1&fufu_wan=1 讀取，不傳給伺服器）
  if (window === window.top && location.hash && location.hash.includes('fufu_idx=')) {
    try {
      const mIdx = location.hash.match(/fufu_idx=(\d+)/);
      const mWan = location.hash.match(/fufu_wan=(\d+)/);
      if (mIdx) localStorage.setItem('__fufu_idx', mIdx[1]);
      if (mWan) localStorage.setItem('__fufu_wan', mWan[1]);
      history.replaceState(null, '', location.pathname + location.search);
    } catch (e) {}
  }

  // 1. 防背景斷線（鎖死所有層級 iframe 的前景可見狀態，避免遊戲心跳中斷）
  if (!window.__fufuAntiSleepInstalled) {
    window.__fufuAntiSleepInstalled = true;
    try {
      Object.defineProperty(document, 'hidden', { get: () => false, configurable: true });
      Object.defineProperty(document, 'webkitHidden', { get: () => false, configurable: true });
      Object.defineProperty(document, 'visibilityState', { get: () => 'visible', configurable: true });
      Object.defineProperty(document, 'webkitVisibilityState', { get: () => 'visible', configurable: true });
    } catch (e) {}
  }

  // 2. 滑鼠自動轉觸控橋 ＋ 回報點擊/滑動比例給頂層邊框做一控多同步
  if (!window.__fufuMouseToTouch) {
    window.__fufuMouseToTouch = true;
    let down = false;
    let startPt = null;
    const makeTouch = (target, e) => new Touch({
      identifier: 1,
      target,
      clientX: e.clientX,
      clientY: e.clientY,
      pageX: e.pageX,
      pageY: e.pageY,
      screenX: e.screenX,
      screenY: e.screenY,
      radiusX: 12,
      radiusY: 12,
      force: 1
    });
    const fire = (type, e) => {
      const cvs = document.querySelector('canvas');
      if (!cvs) return;
      const t = makeTouch(cvs, e);
      const active = (type === 'touchend') ? [] : [t];
      cvs.dispatchEvent(new TouchEvent(type, {
        bubbles: true,
        cancelable: true,
        view: window,
        touches: active,
        targetTouches: active,
        changedTouches: [t]
      }));
    };
    const toRatio = (e) => {
      const w = window.innerWidth || 366;
      const h = window.innerHeight || 583;
      return {
        fx: Math.max(0, Math.min(1, e.clientX / w)),
        fy: Math.max(0, Math.min(1, e.clientY / h)),
        cx: e.clientX,
        cy: e.clientY
      };
    };

    document.addEventListener('mousedown', (e) => {
      if (e.button !== 0 || !e.isTrusted) return;
      const tag = (e.target && e.target.tagName) || '';
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'BUTTON' || tag === 'A') return;
      if (!document.querySelector('canvas')) return;
      down = true;
      startPt = toRatio(e);
      fire('touchstart', e);
    }, true);

    document.addEventListener('mousemove', (e) => {
      if (down) fire('touchmove', e);
    }, true);

    document.addEventListener('mouseup', (e) => {
      if (!down) return;
      down = false;
      fire('touchend', e);
      if (startPt && e.isTrusted) {
        const endPt = toRatio(e);
        const dist = Math.hypot(endPt.cx - startPt.cx, endPt.cy - startPt.cy);
        try {
          if (dist < 12) {
            window.top.postMessage({ type: '__fufu_sync_tap', fx: endPt.fx, fy: endPt.fy }, '*');
          } else {
            window.top.postMessage({
              type: '__fufu_sync_swipe',
              fx1: startPt.fx, fy1: startPt.fy,
              fx2: endPt.fx, fy2: endPt.fy
            }, '*');
          }
        } catch (err) {}
      }
      startPt = null;
    }, true);
  }

  // 3. 引擎級動態鎖幀（預設與雷電一致鎖 10 FPS，可隨時動態切換）
  if (!window.__fufuFpsLocker) {
    window.__fufuFpsLocker = true;
    window.__fufuTargetFps = 10;
    window.__fufuSetFps = (fps) => {
      window.__fufuTargetFps = Math.max(1, Math.min(60, Number(fps) || 10));
      try {
        if (window.cc && window.cc.game && typeof window.cc.game.setFrameRate === 'function') {
          window.cc.game.setFrameRate(window.__fufuTargetFps);
        }
      } catch (e) {}
    };
    setInterval(() => {
      try {
        if (window.cc && window.cc.game && typeof window.cc.game.getFrameRate === 'function') {
          if (window.cc.game.getFrameRate() !== window.__fufuTargetFps) {
            window.cc.game.setFrameRate(window.__fufuTargetFps);
          }
        }
      } catch (e) {}
    }, 3000);
  }
})();
