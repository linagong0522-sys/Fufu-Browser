// background.js -- 安全白名單代理：僅放行側邊欄必要 API，禁止網頁觸發 /api/shutdown 等高權限管理端點
const ALLOWED_PREFIXES = [
  '/api/dock/status/',
  '/api/sync/tap',
  '/api/sync/swipe',
  '/api/rec/event',
  '/api/shot/save',
  '/api/fps',
  '/api/back',
  '/api/migrate',
];

function isAllowedPath(p) {
  if (typeof p !== 'string' || !p.startsWith('/api/') || p.includes('..') || p.includes('://')) {
    return false;
  }
  return ALLOWED_PREFIXES.some((pre) => p === pre || p.startsWith(pre));
}

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || msg.kind !== 'fufu_api') return;
  const srcUrl = (sender && sender.url) || '';
  // 通用化：只接受 http(s) 頁面；sidebar.js 本身有 myIdx 守門，只會由 Fufu 啟動的頁面載入。
  if (!/^https?:\/\//i.test(srcUrl)) {
    sendResponse({ ok: false, error: '拒絕未授權來源' });
    return;
  }
  if (!isAllowedPath(msg.path)) {
    sendResponse({ ok: false, error: 'API 路徑不在側邊欄白名單內' });
    return;
  }
  const url = 'http://127.0.0.1:19888' + msg.path;
  const opt = {
    method: msg.method || (msg.body ? 'POST' : 'GET'),
    headers: { 'X-Fufu-CSRF': '1' }
  };
  if (msg.body !== undefined) {
    opt.headers['Content-Type'] = 'application/json';
    opt.body = JSON.stringify(msg.body);
  }
  fetch(url, opt)
    .then((r) => r.json())
    .then((data) => sendResponse({ ok: true, data }))
    .catch((err) => sendResponse({ ok: false, error: String(err) }));
  return true;
});
