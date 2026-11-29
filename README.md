# 🦊 Fufu Browser（芙芙多開器 ＋ 芙芙Link v5.0）

> **8MB 純 Rust 原生 Windows 多開瀏覽器編排器 ＋ 免費開源 60FPS H.264 遠端雲手機控台**
>
> *A lightweight ~8MB Rust-native multi-instance Chromium orchestrator & OSLink-style 60FPS H.264 WebCodecs remote control suite for Windows.*

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11-0078D6.svg)]()

---

## ✨ 為什麼需要 Fufu Browser？（核心亮點）

還在為傳統安卓模擬器多開吃爆 CPU／RAM，或是每月花錢訂閱遠端串流、雲手機發愁嗎？
**Fufu Browser** 用單一 ~8MB 的純 Rust 原生執行檔，將你的 Windows PC 變成高效能多開與私人雲控中心：

- 🚀 **極致多開瘦身**：
  - **雙顯卡 iGPU + dGPU 自動分流**：DXGI 原生偵測雙顯卡，把掛機視窗自動導流至省電內顯（0 佔獨顯 VRAM），主力視窗留給獨顯。
  - **智慧背景降幀 (`auto_bg_fps`)**：沒在看的背景視窗自動降至 2 FPS 省電省資源，切回前景／遠端觀看／跑腳本毫秒恢復。
  - **共用靜態資源快取 ＋ 分組共享 GPU 池**：大幅減少 SSD 重複寫入與多開記憶體佔用，實測高配機可穩跑 35+ 實例。
  - **工作列單一圖標群組 ＋ 老闆鍵 (`Ctrl+Q`) ＋ 智慧排列與記憶座標**。
- 🎬 **芙芙Link v5.0（對標 OSLink 級免費遠端串流）**：
  - **60FPS 超低延遲 H.264 硬編硬解**：Win32 `PrintWindow` (Per-Monitor DPI v2 零裁切) → FFmpeg **RTX NVENC / libx264** (Main L4.1, 0 B-frame) → WebSocket → 手機／電腦瀏覽器原生 **WebCodecs `VideoDecoder`** 硬體解碼！**免裝任何 APP**，流量僅同畫質 JPEG 的 1/10~1/27。
  - **⊞ 多窗同屏縮圖牆**：一覽全部在線視窗、一鍵勾選房內「1 控 N 同步」、點擊任意卡片秒進高清操作。
  - **動態真高清放大**：遠端觀看單窗時自動暫時放大畫布輸出 3~4 倍像素，離開 3 秒自動還原桌面原尺寸。
  - **直覺輸入體驗**：電腦端零步驟直敲鍵盤＋注音/拼音 IME 接管＋`Ctrl+V` 直接貼上；手機點進輸入框自動滑出底部快捷打字條。
- 🔐 **安全隔離「加密分享小房間」**：
  - 內建一鍵 **Cloudflare Tunnel** 免費加密外網網址（免公網 IP、免開路由器連接埠）。
  - 支援「**1 小時限時 6 碼入場碼**」，嚴格白名單隔離指定視窗（絕不碰你的桌面與其他實例），逾時自動關門防爆破，房主按收回 **0ms 即時斷線踢人**。
- 🤖 **標準 CDP 生態直插**：
  - 每台實例暴露獨立本機 CDP 埠 (`19201+`)，無痛相容 Python / Playwright / Puppeteer / 錄製回放腳本。

---

## 🛠️ 快速開始（Quick Start）

### 1. 下載或從原始碼編譯
確認本機已安裝 [Rust (MSVC)](https://rustup.rs/)：
```powershell
git clone https://github.com/your-account/Fufu-Browser.git  # 請改成你的 GitHub 帳號
cd Fufu-Browser
cargo build --release
Copy-Item .\target\release\fufu-browser.exe .\fufu-browser.exe
```

### 2. （選用但強烈推薦）一鍵安裝官方依賴
執行內建 PowerShell 腳本，直接從各專案官方源下載免安裝 `cloudflared.exe`、`ffmpeg.exe` 與 `Chrome for Testing` 至 `.\bin\`：
```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\setup_bins.ps1
```
> 註：即使不執行此腳本，Fufu Browser 仍會自動使用 Windows 內建 Edge 與 CDP JPEG 串流平滑降級運作！

### 3. 啟動使用
雙擊 `fufu-browser.exe`，自動開啟原生控台視窗（預設僅監聽 `127.0.0.1:19888`）。
- 首次啟動會自動建立 3 台示範實例，可在表格直接填寫任意目標網址（H5 手遊、社群、AI 網頁、工具頁皆可）與自訂代理（`http://` / `socks5://`）。
- 點擊頂部 **「🔗 芙芙Link 分享」** → 開啟外網加密通道 → 建立小房間即可手機免裝 APP 秒連操控！

---

## ⚙️ 進階設定（選用）

| 檔案 / 環境變數 | 說明 |
| :--- | :--- |
| `fufu_wans.json` | 選用多撥路由設定：`[{"wan_id":1,"listen_port":20001,"bind_ip":"192.168.1.10"}]` |
| `FUFU_SCRIPTS_DIR` | 選用外部 Python 自動化腳本資料夾路徑（內含 `config.json`） |
| `FUFU_PYTHON` | 手動指定 Python 直譯器路徑（預設自動搜尋 `LOCALAPPDATA` 與 `PATH`） |
| `FUFU_LD_RECORDS_DIR` | 選用相容 `.record` 操作錄製檔外部資料夾路徑 |

---

## 🏗️ 系統架構（Architecture）

```text
[Windows PC Host — fufu-browser.exe (~8MB Rust)]
 ├── Win32 / DXGI Layer     : Per-Monitor DPI v2 PrintWindow / Job Object / Taskbar AUMID / Dual-GPU
 ├── Chromium / CDP Pool    : Isolated Profiles / Shared GPU Pool / Virtual CDP Proxy (:19201+)
 ├── H.264 Streaming Hub    : BGRA Capture -> FFmpeg (NVENC / libx264 Main L4.1) -> Annex-B Splitter
 ├── WebSocket & Auth Layer : Axum + FIFO Touch Worker + 0ms Kick Broadcast + Timed PIN Rooms
 └── Tunnel Manager         : Built-in Cloudflared Quick Tunnel (Zero-config HTTPS/WSS)
            │
            ▼  (WSS Binary H.264 / Multi-Window Thumbnails)
[Mobile / Desktop Browser — Zero App Install]
 └── WebCodecs VideoDecoder (HW Decode 60FPS) + Multi-Window Wall + Sync 1-to-N + Quick IME
```

---

## 🛡️ 安全與隱私聲明

- 預設僅綁定本機 `127.0.0.1:19888`，並實施嚴格 CORS 白名單與 Windows DPAPI 本機帳密加密。
- 訪客分享小房間採獨立防爆破速率限制、高熵 `auth_nonce` 簽章 Cookie、白名單台號隔離與 0ms 即時收回斷線。
- 請僅用於合法之多視窗管理、跨裝置遠端操控與自動化測試，嚴禁任何違反目標服務條款或未授權存取行為。

## 🛡️ 安全模型與已知限制（請務必閱讀）

本專案是「本機優先」的工具，不是 Zero-Trust SaaS。請先理解以下邊界：

- **主控台只應在本機使用**：預設綁定 `127.0.0.1:19888`；`listen_lan=true` 會綁 `0.0.0.0`，但**沒有 TLS**，只適合可信任的區網。
- **Cloudflare Tunnel 會把整個主控台暴露到公網**，不只是 `/s/:token` 分享頁。遠端登入通行碼保存在 `fufu_remote_pass.txt`（明文檔），請妥善保管；不要把主控台 tunnel URL 當成分享連結傳給朋友。
- **分享小房間**：`/s/:token` 與 `/api/guest/:token/*` 是獨立訪客流程；房主可用 `allowed_ids`、`can_control`、`can_scripts`、`can_sync` 限縮。6 碼入場碼有 per-link 失敗鎖定（10 次／15 分鐘），但仍建議只發給可信任的人。
- **本機 API 需要 `X-Fufu-CSRF: 1`**：非訪客的 `/api/*` POST 必須帶這個標頭；一般網頁無法在無 preflight 下送出。若你用 curl／Python 直接呼叫，請自行加 `-H "X-Fufu-CSRF: 1"`。
- **CDP 埠是高權限本機介面**：`19200+idx` 與虛擬 CDP `19201+` 只綁 loopback，但任何本機程式都應視為可控制瀏覽器實例。請勿在不受信任的環境執行來源不明的自動化腳本。
- **擴充功能**：`fufu_ext` 只在 `http(s)` 頁面注入，sidebar 需有 `fufu_idx` 才會顯示；已移除自動帳密收集／回填與全站 prototype 覆寫。仍請只載入你信任的版本。
- **帳密**：`fufu_accounts.json` 以 Windows DPAPI 加密；`GET /api/account/:idx` 只回傳 `user` 與 `has_pass`，**不再回傳明文密碼**。`fufu_config.json` 的 `custom_proxy` 可能是明文（含 proxy 帳密），請勿提交。
- **共用資源快取**：需設定 `FUFU_ASSET_HOSTS=cdn.example.com`（逗號分隔多個 host）才會啟用；未設定時不快取，避免把特定 CDN 寫死。
- **資料目錄**：`profiles/`、`pools/`、`records/`、`recordings/`、`shared_asset_cache/`、`shots/` 內含 Cookie／錄製／截圖等敏感資料，已列入 `.gitignore`，切勿 `git add -f`。
- **自動化與遊戲條款**：本工具可執行本機腳本與錄製重放；請自行確認目標服務的 ToS 與當地法律，勿用於未授權存取、外掛或破壞服務。

## 📦 第三方授權（Third-Party Notices）

本 repo 的**原始碼**採 MIT。執行 `scripts/setup_bins.ps1` 會另外下載：

- **FFmpeg**（gyan.dev essentials，含 libx264）：**GPLv3**。本 repo 不打包 `bin/ffmpeg.exe`；若你要重新散布含 FFmpeg 的 release，必須遵守 GPLv3（提供對應源碼／授權）。
- **cloudflared**：Apache-2.0，需保留其 NOTICE。
- **Chrome for Testing**：受 Google Chrome 條款約束，不是可自由再散布的 BSD Chromium。

完整清單與注意事項見 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)。安全揭露方式見 [`SECURITY.md`](SECURITY.md)。

> ⚠️ `setup_bins.ps1` 目前直接下載上游 latest，未附 checksum／簽章驗證。若你的環境需要供應鏈驗證，請自行在下載後比對官方 SHA256，或改用你信任的內部鏡像。

## 🧩 選用外掛（不在本 repo）

`migrate_from_ld.py` 與 `ai_script_gen.py` 是**選用外掛**，未隨 repo 提供。沒有這兩個檔案時，「雷電匯入」與「AI 意錄」按鈕會回報找不到腳本；其餘功能不受影響。請自行放置於執行檔同目錄，或不要使用這兩個功能。

## 📄 License

本專案採用 [MIT License](LICENSE) 開源釋出。歡迎提 Issue、PR 與點亮 ⭐ Star！
