use crate::winapi;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const DEFAULT_URL: &str = "https://www.google.com";
pub const MOBILE_UA: &str = "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36";

fn external_manifest_path() -> Option<PathBuf> {
    std::env::var("FUFU_EXTERNAL_MANIFEST")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.exists())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncGroup {
    pub name: String,
    pub ids: Vec<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSettings {
    #[serde(default = "default_true")]
    pub mute_audio: bool,
    #[serde(default = "default_batch_interval")]
    pub batch_interval_ms: u64,
    #[serde(default = "default_win_preset")]
    pub win_preset: String, // "standard" | "compact" | "mini"
    #[serde(default = "default_tile_cols")]
    pub tile_cols: usize,
    #[serde(default = "default_max_conc")]
    pub max_concurrent_scripts: usize,
    #[serde(default)]
    pub watchdog_enabled: bool,
    #[serde(default = "default_layout_mode")]
    pub layout_mode: String, // "ld_1to1" | "full"
    #[serde(default = "default_sync_groups")]
    pub sync_groups: Vec<SyncGroup>,
    #[serde(default)]
    pub listen_lan: bool, // 預設 false：僅監聽 127.0.0.1（Cloudflare Tunnel 照常可用）；需區網手機直連才開啟
    #[serde(default = "default_true")]
    pub block_trackers: bool, // 精準封鎖外殼頁 1x1 Google 追蹤像素（每台省 41MB，0% 影響遊戲與紅包）
    #[serde(default = "default_true")]
    pub group_taskbar: bool, // 像雷電模擬器一樣：把全部遊戲視窗合併成工作列「單一圖標群組」，點開再選台！
    #[serde(default = "default_true")]
    pub auto_bg_fps: bool, // 智慧背景降幀：沒在看的背景掛機視窗自動降為 bg_fps，點回前景或跑腳本秒恢復正常幀率！
    #[serde(default = "default_bg_fps")]
    pub bg_fps: u16, // 背景省電幀率（1~5 FPS，預設 2 FPS）
    #[serde(default = "default_true")]
    pub shared_cache: bool, // 2-2 共用遊戲靜態資源快取（省 ~9.7 GB SSD、開機進遊戲秒載，絕不碰登入與紅包！）
    #[serde(default)]
    pub use_chromium: bool, // 2-3 純淨 Chromium ＋ Zero-Extension 無擴充模式（獨立 profiles_chromium，不影響原 Edge！）
    #[serde(default)]
    pub shared_gpu_pool: bool, // 2-4 按多撥 WAN IP 分組共享 GPU 池（每 5 台共享 1 顆 GPU 行程，立省 ~8.5GB RAM，虛擬 CDP 100% 相容！）
}

fn default_true() -> bool {
    true
}
fn default_bg_fps() -> u16 {
    2
}
fn default_layout_mode() -> String {
    "ld_1to1".to_string()
}
fn default_batch_interval() -> u64 {
    1200
}
fn default_win_preset() -> String {
    "standard".to_string()
}
fn default_tile_cols() -> usize {
    6
}
fn default_max_conc() -> usize {
    5
}
fn default_sync_groups() -> Vec<SyncGroup> {
    vec![SyncGroup {
        name: "第一組".to_string(),
        ids: vec![3, 11, 24, 25],
    }]
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            mute_audio: true,
            batch_interval_ms: 1200,
            win_preset: "standard".to_string(),
            tile_cols: 6,
            max_concurrent_scripts: 5,
            watchdog_enabled: false,
            layout_mode: default_layout_mode(),
            sync_groups: default_sync_groups(),
            listen_lan: false,
            block_trackers: true,
            group_taskbar: true,
            auto_bg_fps: true,
            bg_fps: 2,
            shared_cache: true,
            use_chromium: false,
            shared_gpu_pool: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceConfig {
    pub idx: u16,
    pub note: String,
    pub ld_ip: String,
    pub wan: u16,
    pub custom_proxy: String,
    pub fps: u16,
    pub low_dpr: bool,
    /// true = 改走 chrome_igpu.exe（Windows 圖形設省電 GPU = 內顯，吃系統 RAM 零佔獨立顯卡顯存！）
    #[serde(default)]
    pub use_igpu: bool,
    /// 自訂開啟網址（留空則開啟預設首頁，可任意填寫 H5 遊戲／網頁／AI／社群網址）
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceStatus {
    pub idx: u16,
    pub note: String,
    pub ld_ip: String,
    pub wan: u16,
    pub custom_proxy: String,
    pub fps: u16,
    pub low_dpr: bool,
    pub use_igpu: bool,
    pub url: String,
    pub cdp_port: u16,
    pub running: bool,
    pub ram_mb: f64,
}

#[derive(Debug, Clone)]
pub struct LaunchOutcome {
    pub msg: String,
    pub pid: Option<u32>,
    /// 若為 Some(19900+wan)，表示以階段 2-4 分組共享 GPU 池模式啟動，主控須掛載虛擬 CDP 埠 19200+idx
    pub pool_port: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedWinPos {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// 方案內儲存的「效能與畫面偏好」（刻意排除 sync_groups / listen_lan，避免匯入他人方案覆蓋自己的分組與區網設定！）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetGlobalFields {
    #[serde(default = "default_true")]
    pub mute_audio: bool,
    #[serde(default = "default_batch_interval")]
    pub batch_interval_ms: u64,
    #[serde(default = "default_win_preset")]
    pub win_preset: String,
    #[serde(default = "default_tile_cols")]
    pub tile_cols: usize,
    #[serde(default = "default_max_conc")]
    pub max_concurrent_scripts: usize,
    #[serde(default)]
    pub watchdog_enabled: bool,
    #[serde(default = "default_layout_mode")]
    pub layout_mode: String,
    #[serde(default = "default_true")]
    pub block_trackers: bool,
    #[serde(default = "default_true")]
    pub group_taskbar: bool,
    #[serde(default = "default_true")]
    pub auto_bg_fps: bool,
    #[serde(default = "default_bg_fps")]
    pub bg_fps: u16,
    #[serde(default = "default_true")]
    pub shared_cache: bool,
    #[serde(default)]
    pub use_chromium: bool,
    #[serde(default)]
    pub shared_gpu_pool: bool,
}

impl From<&GlobalSettings> for PresetGlobalFields {
    fn from(s: &GlobalSettings) -> Self {
        Self {
            mute_audio: s.mute_audio,
            batch_interval_ms: s.batch_interval_ms,
            win_preset: s.win_preset.clone(),
            tile_cols: s.tile_cols,
            max_concurrent_scripts: s.max_concurrent_scripts,
            watchdog_enabled: s.watchdog_enabled,
            layout_mode: s.layout_mode.clone(),
            block_trackers: s.block_trackers,
            group_taskbar: s.group_taskbar,
            auto_bg_fps: s.auto_bg_fps,
            bg_fps: s.bg_fps,
            shared_cache: s.shared_cache,
            use_chromium: s.use_chromium,
            shared_gpu_pool: s.shared_gpu_pool,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetInstanceTuning {
    pub fps: u16,
    pub low_dpr: bool,
    #[serde(default)]
    pub use_igpu: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPreset {
    pub name: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub created_at: u64,
    pub settings: PresetGlobalFields,
    /// 各台號的獨立效能調校（絕不包含個資/多撥IP/代理，分享給他人 100% 安全！）
    #[serde(default)]
    pub instances: HashMap<u16, PresetInstanceTuning>,
}

pub struct BrowserManager {
    pub base_dir: PathBuf,
    pub config_path: PathBuf,
    pub settings_path: PathBuf,
    pub positions_path: PathBuf,
    pub presets_path: PathBuf,
    pub manifest_poc_path: PathBuf,
    pub configs: HashMap<u16, InstanceConfig>,
    pub settings: GlobalSettings,
    pub launched_pids: HashMap<u16, u32>,
}

impl BrowserManager {
    pub fn load(base_dir: PathBuf) -> Self {
        let config_path = base_dir.join("fufu_config.json");
        let settings_path = base_dir.join("fufu_settings.json");
        let positions_path = base_dir.join("fufu_positions.json");
        let presets_path = base_dir.join("fufu_presets.json");
        let manifest_poc_path = base_dir.join("manifest_poc.json");
        let mut configs: HashMap<u16, InstanceConfig> = HashMap::new();

        if let Some(mpath) = external_manifest_path() {
            if let Ok(raw) = fs::read_to_string(&mpath) {
                if let Ok(map) = serde_json::from_str::<HashMap<String, Value>>(&raw) {
                    for (k, v) in map {
                        if let Ok(idx) = k.parse::<u16>() {
                            let ld_ip = v
                                .get("ip")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let last_oct: u16 = ld_ip
                                .split('.')
                                .last()
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            let wan = last_oct / 10;
                            configs.insert(
                                idx,
                                InstanceConfig {
                                    idx,
                                    note: format!("實例 #{:03}", idx),
                                    ld_ip,
                                    wan,
                                    custom_proxy: String::new(),
                                    fps: 10,
                                    low_dpr: false,
                                    use_igpu: false,
                                    url: String::new(),
                                },
                            );
                        }
                    }
                }
            }
        }

        if let Ok(raw) = fs::read_to_string(&config_path) {
            if let Ok(saved) = serde_json::from_str::<Vec<InstanceConfig>>(&raw) {
                for item in saved {
                    configs.insert(item.idx, item);
                }
            }
        }

        // 開箱即用：首次啟動自動建立 3 台示範實例，新用戶零門檻直接點擊啟動！
        if configs.is_empty() {
            for idx in 1..=3u16 {
                configs.insert(
                    idx,
                    InstanceConfig {
                        idx,
                        note: format!("實例 #{:03}", idx),
                        ld_ip: "直連".to_string(),
                        wan: 0,
                        custom_proxy: String::new(),
                        fps: 15,
                        low_dpr: false,
                        use_igpu: false,
                        url: String::new(),
                    },
                );
            }
        }

        let settings = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|s| serde_json::from_str::<GlobalSettings>(&s).ok())
            .unwrap_or_default();

        let mgr = Self {
            base_dir,
            config_path,
            settings_path,
            positions_path,
            presets_path,
            manifest_poc_path,
            configs,
            settings,
            launched_pids: HashMap::new(),
        };
        mgr.save_config();
        mgr.save_settings();
        mgr
    }

    pub fn save_config(&self) {
        let mut list: Vec<&InstanceConfig> = self.configs.values().collect();
        list.sort_by_key(|c| c.idx);
        if let Ok(txt) = serde_json::to_string_pretty(&list) {
            let _ = winapi::atomic_write(&self.config_path, txt.as_bytes());
        }
    }

    pub fn save_settings(&self) {
        if let Ok(txt) = serde_json::to_string_pretty(&self.settings) {
            let _ = winapi::atomic_write(&self.settings_path, txt.as_bytes());
        }
    }

    /// 依設定檔回傳啟動視窗 (寬, 高)：
    /// - ld_1to1 模式：左側遊戲+12.5%頂條精準 9:16（同雷電 540×960，遊戲區剛好 360×560 等比！）
    /// - full 模式：左側滿版遊戲區精準 360:560
    pub fn win_size_from_preset(&self) -> (i32, i32) {
        let is_ld = self.settings.layout_mode == "ld_1to1";
        match self.settings.win_preset.as_str() {
            "compact" => if is_ld { (352, 558) } else { (352, 494) },
            "mini" => if is_ld { (290, 449) } else { (290, 398) },
            _ => if is_ld { (419, 678) } else { (424, 606) },
        }
    }

    /// 檢查 .\\bin\chromium\chrome.exe 是否已就緒
    pub fn has_bundled_chromium(&self) -> bool {
        self.base_dir
            .join("bin")
            .join("chromium")
            .join("chrome.exe")
            .exists()
    }

    /// 優先選擇 Microsoft Edge（確保 100% 保留現有 25 台已搬家的 Edge DPAPI/App-Bound 免登 Cookie！），
    /// 若本機另裝了純淨內嵌 Chromium 則保留備援，絕不讓系統 Chrome 137+ 搶走導致 --load-extension 失效。
    pub fn find_browser_exe(&self) -> Result<String, String> {
        let bundled = self.base_dir.join("bin").join("chromium").join("chrome.exe");
        let cands = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        for c in cands {
            if Path::new(c).exists() {
                return Ok(c.to_string());
            }
        }
        if bundled.exists() {
            return Ok(bundled.to_string_lossy().to_string());
        }
        Err("找不到 Edge 或 Chrome 執行檔".to_string())
    }

    pub fn is_cdp_alive(port: u16) -> bool {
        TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", port).parse().unwrap(),
            Duration::from_millis(40),
        )
        .is_ok()
    }

    pub async fn is_cdp_alive_async(port: u16) -> bool {
        tokio::time::timeout(
            Duration::from_millis(80),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
    }

    /// 原生 Win32 ToolHelp Snapshot + K32GetProcessMemoryInfo 毫秒級查詢每台總 RAM (MB)，零 PowerShell！
    pub fn query_all_ram_mb(&self) -> HashMap<u16, f64> {
        winapi::query_ram_mb_by_idx(&self.launched_pids)
    }

    pub fn list_status(&self) -> Vec<InstanceStatus> {
        let mut ids: Vec<u16> = self.configs.keys().copied().collect();
        ids.sort();
        // P1 修補：不要 per-id 開 OS thread（500 台會一次噴 500 條）。
        // 以 8 條為一批，最多同時 8 條 thread；總量仍遠低於原本。
        let mut alive_map: HashMap<u16, bool> = HashMap::new();
        let mut any_running = false;
        for chunk in ids.chunks(8) {
            let results: Vec<(u16, bool)> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|&idx| {
                        scope.spawn(move || (idx, Self::is_cdp_alive(19200 + idx)))
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|h| h.join().ok())
                    .collect()
            });
            for (idx, ok) in results {
                if ok {
                    any_running = true;
                }
                alive_map.insert(idx, ok);
            }
        }
        let ram_map = if any_running {
            self.query_all_ram_mb()
        } else {
            HashMap::new()
        };

        self.write_manifest_poc_from_map(&alive_map);

        ids.into_iter()
            .map(|idx| {
                let c = &self.configs[&idx];
                let port = 19200 + idx;
                let running = *alive_map.get(&idx).unwrap_or(&false);
                let ram_mb = if running {
                    *ram_map.get(&idx).unwrap_or(&0.0)
                } else {
                    0.0
                };
                InstanceStatus {
                    idx: c.idx,
                    note: c.note.clone(),
                    ld_ip: c.ld_ip.clone(),
                    wan: c.wan,
                    custom_proxy: c.custom_proxy.clone(),
                    fps: c.fps,
                    low_dpr: c.low_dpr,
                    use_igpu: c.use_igpu,
                    url: c.url.clone(),
                    cdp_port: port,
                    running,
                    ram_mb,
                }
            })
            .collect()
    }

    fn write_manifest_poc_from_map(&self, alive_map: &HashMap<u16, bool>) {
        let mut out = serde_json::Map::new();
        let mut ids: Vec<u16> = self.configs.keys().copied().collect();
        ids.sort();
        for idx in ids {
            if *alive_map.get(&idx).unwrap_or(&false) {
                let port = 19200 + idx;
                let c = &self.configs[&idx];
                out.insert(
                    idx.to_string(),
                    json!({
                        "cdp": format!("http://127.0.0.1:{}/json", port),
                        "device": format!("pc-edge-{:03}", idx),
                        "index": format!("{:03}", idx),
                        "ip": "127.0.0.1",
                        "name": format!("PC-Edge-{}", idx),
                        "ld_ip": c.ld_ip,
                        "wan": c.wan,
                        "proxy_port": if c.wan > 0 { 20000 + c.wan } else { 0 },
                        "port": port,
                        "ws_base": format!("ws://127.0.0.1:{}", port)
                    }),
                );
            }
        }
        if let Ok(s) = serde_json::to_string_pretty(&Value::Object(out)) {
            // 僅在內容有實質變動時寫入磁碟，減少無謂 SSD 寫入
            let same = fs::read_to_string(&self.manifest_poc_path)
                .map(|old| old == s)
                .unwrap_or(false);
            if !same {
                let _ = winapi::atomic_write(&self.manifest_poc_path, s.as_bytes());
            }
        }
    }

    pub fn sync_manifest_poc(&self) {
        let _ = self.list_status();
    }

    /// 若 Edge Profile 因曾拉到雲端實驗種子而將 fufu_ext 標記為 16777216 (DISABLE_UNSUPPORTED_DEVELOPER_EXTENSION)，
    /// 只做「針對性外科手術」：備份並移除 `Secure Preferences`，清掉 `Local State` 內污染的 variations 種子。
    /// **絕不刪除 History / Bookmarks / Preferences / Extensions / 其他使用者資料。**
    fn heal_profile_if_ext_blocked(profile_dir: &Path) {
        let sp_path = profile_dir.join("Default").join("Secure Preferences");
        let raw = match fs::read_to_string(&sp_path) {
            Ok(s) => s,
            Err(_) => return,
        };
        let blocked = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| {
                v.pointer("/extensions/settings")
                    .and_then(|m| m.as_object())
                    .map(|obj| {
                        obj.values().any(|ext| {
                            let is_fufu = ext
                                .get("path")
                                .and_then(|p| p.as_str())
                                .map(|s| s.to_lowercase().contains("fufu_ext"))
                                .unwrap_or(false);
                            let has_16777216 = ext
                                .get("disable_reasons")
                                .and_then(|r| r.as_array())
                                .map(|arr| arr.iter().any(|x| x.as_u64() == Some(16777216)))
                                .unwrap_or(false);
                            is_fufu && has_16777216
                        })
                    })
            })
            .unwrap_or(false);

        if !blocked {
            return;
        }

        // 1. 只備份再移除 Secure Preferences（Chrome/Edge 會自動重建；不動 History/Bookmarks）。
        let sp_bak = profile_dir.join("Default").join("Secure Preferences.bak");
        if !sp_bak.exists() {
            let _ = fs::write(&sp_bak, &raw);
        }
        let _ = fs::remove_file(&sp_path);

        // 2. 只清掉 Local State 內的 variations 種子，保留 os_crypt 與其他所有設定。
        let ls_path = profile_dir.join("Local State");
        let ls_bak = profile_dir.join("Local State.bak");
        if let Ok(ls_raw) = fs::read_to_string(&ls_path) {
            if !ls_bak.exists() {
                let _ = fs::write(&ls_bak, &ls_raw);
            }
            if let Ok(mut ls_val) = serde_json::from_str::<Value>(&ls_raw) {
                if let Some(obj) = ls_val.as_object_mut() {
                    obj.remove("variations");
                    obj.remove("variations_country");
                    obj.remove("variations_permanent_consistency_country");
                }
                if let Ok(txt) = serde_json::to_string(&ls_val) {
                    let _ = winapi::atomic_write(&ls_path, txt.as_bytes());
                }
            }
        }
    }

    /// 啟動單台遊戲實例（支援獨立 Edge / 獨立純淨 Chromium / 階段 2-4 按多撥 WAN 分組共享 GPU 池！）
    pub fn launch_instance(&self, idx: u16, slot_pos: usize) -> Result<LaunchOutcome, String> {
        let cfg = self
            .configs
            .get(&idx)
            .ok_or_else(|| format!("找不到台號 #{}", idx))?;
        let port = 19200 + idx;
        if Self::is_cdp_alive(port) {
            return Ok(LaunchOutcome {
                msg: format!("#{:03} 已在運行中 (port {})", idx, port),
                pid: None,
                pool_port: None,
            });
        }

        let proxy_arg: Option<String> = if !cfg.custom_proxy.trim().is_empty() {
            Some(cfg.custom_proxy.trim().to_string())
        } else if cfg.wan > 0 {
            let pport = 20000 + cfg.wan;
            if !Self::is_cdp_alive(pport) {
                return Err(format!(
                    "台號 #{:03} 指定多撥 IP{} (127.0.0.1:{}) 未就緒！若為 IP5 請先關閉雷電 21 號再跑 00_綁定多撥IP。",
                    idx, cfg.wan, pport
                ));
            }
            Some(format!("http://127.0.0.1:{}", pport))
        } else {
            None
        };

        let use_shared_pool = self.settings.shared_gpu_pool
            && self.has_bundled_chromium()
            && cfg.wan > 0
            && cfg.custom_proxy.trim().is_empty();
        let use_pure_chromium =
            use_shared_pool || (self.settings.use_chromium && self.has_bundled_chromium());

        let browser = if use_pure_chromium {
            let bin_dir = self.base_dir.join("bin").join("chromium");
            let main_exe = bin_dir.join("chrome.exe");
            if cfg.use_igpu {
                match self.ensure_igpu_ready() {
                    Ok(igpu_exe) => igpu_exe.to_string_lossy().to_string(),
                    Err(_) => main_exe.to_string_lossy().to_string(),
                }
            } else {
                main_exe.to_string_lossy().to_string()
            }
        } else {
            self.find_browser_exe()?
        };

        let (ww, wh) = self.win_size_from_preset();
        let win_x = 30 + (slot_pos % 6) as i32 * (ww - 20).max(160);
        let win_y = 30 + ((slot_pos / 6) % 3) as i32 * 90;
        let base_url = if cfg.url.trim().is_empty() {
            DEFAULT_URL
        } else {
            cfg.url.trim()
        };
        // 通用化：即使使用者網址自帶 #fragment，也要把 fufu_idx 疊上去；
        // 已含 fufu_idx 則不重複。
        let launch_url = if base_url.contains("fufu_idx=") {
            base_url.to_string()
        } else if let Some((head, frag)) = base_url.split_once('#') {
            format!("{}#{}&fufu_idx={}&fufu_wan={}", head, frag, idx, cfg.wan)
        } else {
            format!("{}#fufu_idx={}&fufu_wan={}", base_url, idx, cfg.wan)
        };

        // 🧬 階段 2-4：按多撥 WAN IP 分組共享 GPU 池（同多撥 IP 的 5 台共用 1 顆純淨 Chromium ＋ 1 顆 GPU 行程！）
        if use_shared_pool {
            let pool_port = 19900 + cfg.wan;
            let pool_dir = self.base_dir.join("pools").join(format!("pool_ip{}", cfg.wan));
            let profile_name = format!("Profile_{:03}", idx);
            fs::create_dir_all(&pool_dir).map_err(|e| e.to_string())?;
            let pool_already_running = Self::is_cdp_alive(pool_port);

            let mut args: Vec<String> = Vec::new();
            if !pool_already_running {
                args.push(format!("--remote-debugging-port={}", pool_port));
            }
            args.extend([
                format!("--user-data-dir={}", pool_dir.to_string_lossy()),
                format!("--profile-directory={}", profile_name),
                format!("--user-agent={}", MOBILE_UA),
                "--touch-events=enabled".to_string(),
                format!("--app={}", launch_url),
                format!("--window-size={},{}", ww, wh),
                format!("--window-position={},{}", win_x, win_y),
                "--disable-background-timer-throttling".to_string(),
                "--disable-backgrounding-occluded-windows".to_string(),
                "--disable-renderer-backgrounding".to_string(),
                "--disable-features=BackForwardCache,CalculateNativeWinOcclusion,IntensiveWakeUpThrottling,MediaRouter,OptimizationHints,SpareRendererForSitePerProcess,Prerender2".to_string(),
                "--disable-breakpad".to_string(),
                "--disable-crash-reporter".to_string(),
                "--js-flags=--max-old-space-size=384".to_string(),
                "--disk-cache-size=20971520".to_string(),
                "--autoplay-policy=no-user-gesture-required".to_string(),
                "--disable-extensions".to_string(),
                "--test-type".to_string(),
                "--disable-infobars".to_string(),
                "--disable-sync".to_string(),
                "--disable-component-update".to_string(),
                "--disable-background-networking".to_string(),
                "--disable-default-apps".to_string(),
                "--no-first-run".to_string(),
                "--no-default-browser-check".to_string(),
                "--disable-popup-blocking".to_string(),
            ]);
            if self.settings.mute_audio {
                args.push("--mute-audio".to_string());
            }
            if cfg.low_dpr {
                args.push("--force-device-scale-factor=1".to_string());
            }
            if let Some(p) = proxy_arg {
                args.push(format!("--proxy-server={}", p));
                args.push("--proxy-bypass-list=127.0.0.1;localhost".to_string());
                args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string());
            }

            let _child = Command::new(&browser)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("分組池啟動失敗: {}", e))?;

            // 若為該多撥池的第一台，等待真實池 CDP 埠 (:19900+wan) 就緒（最多 8 秒），避免高負載時第 2 台搶建主行程！
            if !pool_already_running {
                for _ in 0..80 {
                    if Self::is_cdp_alive(pool_port) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }

            // 共享池 PID 由多台共用，絕不單綁進 launched_pids[首台]（避免前景降幀與 RAM 分母誤判！）
            return Ok(LaunchOutcome {
                msg: format!(
                    "#{:03} 啟動中 (共享GPU池 IP{} -> 虛擬埠 {})",
                    idx, cfg.wan, port
                ),
                pid: None,
                pool_port: Some(pool_port),
            });
        }

        let profile_root = if use_pure_chromium {
            "profiles_chromium"
        } else {
            "profiles"
        };
        let profile_dir = self
            .base_dir
            .join(profile_root)
            .join(format!("profile-{:03}", idx));
        let ext_dir = self.base_dir.join("fufu_ext");
        fs::create_dir_all(&profile_dir).map_err(|e| e.to_string())?;
        if !use_pure_chromium {
            Self::heal_profile_if_ext_blocked(&profile_dir);
        }

        let mut args: Vec<String> = vec![
            format!("--remote-debugging-port={}", port),
            // 安全封口：不再加 --remote-allow-origins=*（本機 Rust/Python 直連 WS 不帶 Origin，瀏覽器外站無法跨站劫持 CDP！）
            format!("--user-data-dir={}", profile_dir.to_string_lossy()),
            format!("--user-agent={}", MOBILE_UA),
            "--touch-events=enabled".to_string(),
            format!("--app={}", launch_url),
            format!("--window-size={},{}", ww, wh),
            format!("--window-position={},{}", win_x, win_y),
            "--disable-background-timer-throttling".to_string(),
            "--disable-backgrounding-occluded-windows".to_string(),
            "--disable-renderer-backgrounding".to_string(),
            // 記憶體瘦身：關閉 BackForwardCache、SpareRenderer（省每台 2 顆預熱空進程）、Prerender2、MediaRouter、OptimizationHints
            "--disable-features=BackForwardCache,CalculateNativeWinOcclusion,IntensiveWakeUpThrottling,MediaRouter,OptimizationHints,SpareRendererForSitePerProcess,Prerender2".to_string(),
            "--disable-breakpad".to_string(),
            "--disable-crash-reporter".to_string(),
            "--js-flags=--max-old-space-size=384".to_string(),
            "--disk-cache-size=20971520".to_string(),
            "--autoplay-policy=no-user-gesture-required".to_string(),
            "--disable-sync".to_string(),
            "--disable-component-update".to_string(),
            "--disable-background-networking".to_string(),
            "--disable-default-apps".to_string(),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-popup-blocking".to_string(),
        ];

        // 傳統 Edge 模式才載入 fufu_ext；純淨 Chromium 模式完全免擴充（改由 cdp_worker 隔離世界注入！）
        if !use_pure_chromium {
            args.push(format!("--disable-extensions-except={}", ext_dir.to_string_lossy()));
            args.push(format!("--load-extension={}", ext_dir.to_string_lossy()));
        } else {
            args.push("--disable-extensions".to_string());
            // 隱藏 Chrome for Testing 上方「僅供自動測試」56px 資訊橫幅（實測 outH-inH=37px 超乾淨！）
            args.push("--test-type".to_string());
            args.push("--disable-infobars".to_string());
        }

        if self.settings.mute_audio {
            args.push("--mute-audio".to_string());
        }
        if cfg.low_dpr {
            args.push("--force-device-scale-factor=1".to_string());
        }
        if let Some(p) = proxy_arg {
            args.push(format!("--proxy-server={}", p));
            args.push("--proxy-bypass-list=127.0.0.1;localhost".to_string());
            args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string());
        }

        let child = Command::new(&browser)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("啟動失敗: {}", e))?;

        let pid = child.id();
        Ok(LaunchOutcome {
            msg: format!("#{:03} 啟動中 (port {})", idx, port),
            pid: Some(pid),
            pool_port: None,
        })
    }

    /// 原生 Win32 終止指定獨立台號的主進程與所有子行程（P0-2 鐵壁保護：若該 PID 下仍有其他台號視窗，嚴禁連坐誤殺！）
    pub fn stop_instance(&self, idx: u16) -> Result<(), String> {
        let all_wins = winapi::enum_fufu_windows(&self.launched_pids);
        let mut pid_idx_count: HashMap<u32, usize> = HashMap::new();
        for w in &all_wins {
            *pid_idx_count.entry(w.pid).or_insert(0) += 1;
        }
        let mut target_pids = Vec::new();
        for w in &all_wins {
            if w.idx == idx && *pid_idx_count.get(&w.pid).unwrap_or(&0) <= 1 {
                target_pids.push(w.pid);
            }
        }
        if let Some(&pid) = self.launched_pids.get(&idx) {
            if *pid_idx_count.get(&pid).unwrap_or(&0) <= 1 && !target_pids.contains(&pid) {
                target_pids.push(pid);
            }
        }
        for pid in target_pids {
            let _ = winapi::kill_process_tree(pid);
        }
        Ok(())
    }

    /// 原生 Win32 毫秒級將指定台號遊戲視窗置頂（零 PowerShell！）
    pub fn bring_to_front(&self, idx: u16) -> Result<(), String> {
        for w in winapi::enum_fufu_windows(&self.launched_pids) {
            if w.idx == idx {
                winapi::restore_and_front(w.hwnd);
                break;
            }
        }
        Ok(())
    }

    /// 原生 Win32 進階智慧排列：永遠鎖定 9:16 直屏比例、絕不壓扁，排數多時自動垂直微疊不超出螢幕！（< 5ms，零 PowerShell！）
    pub fn tile_windows(&self, cols: usize, auto_fit: bool) -> Result<usize, String> {
        let sorted = winapi::enum_fufu_windows(&self.launched_pids);
        let cnt = sorted.len();
        if cnt == 0 {
            return Ok(0);
        }
        let wa = winapi::primary_work_area();
        let (def_w, def_h) = self.win_size_from_preset();
        let cols = cols.clamp(1, 12);
        let rows = (cnt + cols - 1) / cols;
        let aspect_hw = if self.settings.layout_mode == "ld_1to1" {
            640.0 / 360.0
        } else {
            560.0 / 360.0
        };

        let (w, h) = if auto_fit {
            let cell_w = wa.w / cols as i32;
            let max_h = 680.min(((wa.h as f64) * 0.62).floor() as i32);
            let gw = 175.max(cell_w - 59);
            let mut h = ((gw as f64) * aspect_hw).round() as i32 + 38;
            if h > max_h {
                h = max_h;
            }
            if h < 340 {
                h = 340;
            }
            let mut w = (((h - 38) as f64) / aspect_hw).round() as i32 + 59;
            if w > cell_w {
                w = cell_w;
            }
            if w < 240 {
                w = 240;
            }
            (w, h)
        } else {
            (def_w, def_h)
        };

        let step_x = if cols > 1 && w * (cols as i32) > wa.w {
            80.max((wa.w - w) / (cols as i32 - 1))
        } else {
            w
        };
        let step_y = if rows > 1 && h * (rows as i32) > wa.h {
            48.max((wa.h - h) / (rows as i32 - 1))
        } else {
            h
        };

        let wa_right = wa.x + wa.w;
        let wa_bottom = wa.y + wa.h;
        for (i, item) in sorted.iter().enumerate() {
            let col = (i % cols) as i32;
            let row = (i / cols) as i32;
            let mut x = wa.x + col * step_x;
            let mut y = wa.y + row * step_y;
            if x + w > wa_right {
                x = wa_right - w;
            }
            if y + h > wa_bottom {
                y = wa_bottom - h;
            }
            winapi::move_window(item.hwnd, x, y, w, h);
        }
        Ok(cnt)
    }

    /// 原生 Win32 儲存目前所有運行中芙芙視窗的精準位置與大小（原子寫入，零 PowerShell！）
    pub fn save_window_positions(&self) -> Result<usize, String> {
        let wins = winapi::enum_fufu_windows(&self.launched_pids);
        let mut saved: HashMap<String, SavedWinPos> = HashMap::new();
        for w in wins {
            if let Some(r) = winapi::get_window_rect(w.hwnd) {
                saved.insert(
                    w.idx.to_string(),
                    SavedWinPos {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                    },
                );
            }
        }
        let txt = serde_json::to_string_pretty(&saved).map_err(|e| e.to_string())?;
        winapi::atomic_write(&self.positions_path, txt.as_bytes()).map_err(|e| e.to_string())?;
        Ok(saved.len())
    }

    /// 原生 Win32 一鍵將所有運行中芙芙視窗還原到儲存的位置與大小（零 PowerShell！）
    pub fn restore_window_positions(&self) -> Result<usize, String> {
        if !self.positions_path.exists() {
            return Err("尚未儲存過視窗位置，請先排好後按「💾 存位置」".to_string());
        }
        let raw = fs::read_to_string(&self.positions_path).map_err(|e| e.to_string())?;
        let saved: HashMap<String, SavedWinPos> =
            serde_json::from_str(&raw).map_err(|e| format!("位置檔解析失敗: {}", e))?;
        let wins = winapi::enum_fufu_windows(&self.launched_pids);
        let mut cnt = 0usize;
        for w in wins {
            if let Some(rec) = saved.get(&w.idx.to_string()) {
                winapi::move_window(w.hwnd, rec.x, rec.y, rec.w, rec.h);
                cnt += 1;
            }
        }
        Ok(cnt)
    }

    /// 原生 Win32 老闆鍵：毫秒級隱藏或恢復桌面上的所有遊戲小視窗（零 PowerShell！）
    pub fn set_all_windows_visible(&self, show: bool) -> Result<usize, String> {
        let wins = winapi::enum_fufu_windows(&self.launched_pids);
        let cnt = wins.len();
        for w in wins {
            winapi::set_window_visible(w.hwnd, show);
        }
        Ok(cnt)
    }

    /// 像雷電一樣將全部芙芙遊戲小視窗合併成 Windows 工作列單一圖標群組
    pub fn group_taskbar_windows(&self) -> usize {
        winapi::group_fufu_taskbar_windows(&self.launched_pids, None)
    }

    /// 零設定自動就緒內顯執行檔：同步 chrome_igpu.exe 硬連結（失敗改 copy）＋自動寫入 Windows DirectX 省電內顯登錄檔！
    pub fn ensure_igpu_ready(&self) -> Result<PathBuf, String> {
        let bin_dir = self.base_dir.join("bin").join("chromium");
        let main_exe = bin_dir.join("chrome.exe");
        if !main_exe.exists() {
            return Err("尚未安裝純淨 Chromium (bin\\chromium\\chrome.exe)".to_string());
        }
        let igpu_exe = bin_dir.join("chrome_igpu.exe");
        let need_sync = match (fs::metadata(&main_exe), fs::metadata(&igpu_exe)) {
            (Ok(m1), Ok(m2)) => {
                m1.len() != m2.len() || m1.modified().ok() != m2.modified().ok()
            }
            (Ok(_), Err(_)) => true,
            _ => false,
        };
        if need_sync {
            let _ = fs::remove_file(&igpu_exe);
            if fs::hard_link(&main_exe, &igpu_exe).is_err() {
                fs::copy(&main_exe, &igpu_exe)
                    .map_err(|e| format!("建立 chrome_igpu.exe 失敗: {}", e))?;
            }
        }
        let _ = winapi::ensure_igpu_registry_pref(&igpu_exe);
        Ok(igpu_exe)
    }

    pub fn load_presets(&self) -> Vec<SavedPreset> {
        fs::read_to_string(&self.presets_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<SavedPreset>>(&s).ok())
            .unwrap_or_default()
    }

    fn write_presets(&self, list: &[SavedPreset]) -> Result<(), String> {
        let txt = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
        winapi::atomic_write(&self.presets_path, txt.as_bytes()).map_err(|e| e.to_string())
    }

    /// 將目前主控台效能設定與各台 FPS/低顯存/內顯 存成命名方案（同名更新）
    pub fn save_current_as_preset(&self, name: &str, desc: &str) -> Result<SavedPreset, String> {
        let clean_name = name.trim();
        if clean_name.is_empty() || clean_name.chars().count() > 40 {
            return Err("方案名稱須為 1~40 字".to_string());
        }
        let mut instances = HashMap::new();
        for (&idx, c) in &self.configs {
            instances.insert(
                idx,
                PresetInstanceTuning {
                    fps: c.fps,
                    low_dpr: c.low_dpr,
                    use_igpu: c.use_igpu,
                },
            );
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let preset = SavedPreset {
            name: clean_name.to_string(),
            desc: desc.trim().to_string(),
            created_at: now,
            settings: PresetGlobalFields::from(&self.settings),
            instances,
        };
        let mut list = self.load_presets();
        if let Some(pos) = list.iter().position(|p| p.name == clean_name) {
            list[pos] = preset.clone();
        } else {
            list.push(preset.clone());
        }
        self.write_presets(&list)?;
        Ok(preset)
    }

    /// 匯入他人分享的 JSON 方案（安全校驗，絕不覆蓋 sync_groups / 多撥 IP / 自訂代理！）
    pub fn import_preset_json(&self, raw_json: &str) -> Result<SavedPreset, String> {
        let mut preset: SavedPreset =
            serde_json::from_str(raw_json).map_err(|e| format!("方案 JSON 格式錯誤: {}", e))?;
        preset.name = preset.name.trim().to_string();
        if preset.name.is_empty() || preset.name.chars().count() > 40 {
            return Err("匯入方案的 name 須為 1~40 字".to_string());
        }
        preset.settings.batch_interval_ms = preset.settings.batch_interval_ms.clamp(200, 30000);
        preset.settings.tile_cols = preset.settings.tile_cols.clamp(1, 12);
        preset.settings.max_concurrent_scripts = preset.settings.max_concurrent_scripts.clamp(1, 35);
        preset.settings.bg_fps = preset.settings.bg_fps.clamp(1, 10);
        if preset.settings.layout_mode != "full" {
            preset.settings.layout_mode = "ld_1to1".to_string();
        }
        for t in preset.instances.values_mut() {
            t.fps = t.fps.clamp(1, 60);
        }
        let mut list = self.load_presets();
        if let Some(pos) = list.iter().position(|p| p.name == preset.name) {
            list[pos] = preset.clone();
        } else {
            list.push(preset.clone());
        }
        self.write_presets(&list)?;
        Ok(preset)
    }

    pub fn delete_preset(&self, name: &str) -> Result<bool, String> {
        let mut list = self.load_presets();
        let before = list.len();
        list.retain(|p| p.name != name);
        let removed = list.len() != before;
        if removed {
            self.write_presets(&list)?;
        }
        Ok(removed)
    }

    /// 套用指定已存自訂方案（保留使用者原本的分組、備註、多撥 IP 與區網開關）
    pub fn apply_saved_preset(&mut self, name: &str) -> Result<(String, Vec<(u16, u16)>), String> {
        let list = self.load_presets();
        let p = list
            .into_iter()
            .find(|x| x.name == name)
            .ok_or_else(|| format!("找不到方案「{}」", name))?;

        let has_chr = self.has_bundled_chromium();
        self.settings.mute_audio = p.settings.mute_audio;
        self.settings.batch_interval_ms = p.settings.batch_interval_ms.clamp(200, 30000);
        self.settings.win_preset = p.settings.win_preset;
        self.settings.tile_cols = p.settings.tile_cols.clamp(1, 12);
        self.settings.max_concurrent_scripts = p.settings.max_concurrent_scripts.clamp(1, 35);
        self.settings.watchdog_enabled = p.settings.watchdog_enabled;
        self.settings.layout_mode = if p.settings.layout_mode == "full" {
            "full".to_string()
        } else {
            "ld_1to1".to_string()
        };
        self.settings.block_trackers = p.settings.block_trackers;
        self.settings.group_taskbar = p.settings.group_taskbar;
        self.settings.auto_bg_fps = p.settings.auto_bg_fps;
        self.settings.bg_fps = p.settings.bg_fps.clamp(1, 10);
        self.settings.shared_cache = p.settings.shared_cache;
        self.settings.use_chromium = p.settings.use_chromium && has_chr;
        self.settings.shared_gpu_pool = p.settings.shared_gpu_pool && has_chr;
        if self.settings.shared_gpu_pool {
            self.settings.use_chromium = true;
        }

        let mut any_igpu = false;
        let mut fps_updates = Vec::new();
        for (&idx, cfg) in self.configs.iter_mut() {
            if let Some(t) = p.instances.get(&idx) {
                cfg.fps = t.fps.clamp(1, 60);
                cfg.low_dpr = t.low_dpr;
                cfg.use_igpu = t.use_igpu;
                if cfg.use_igpu {
                    any_igpu = true;
                }
                fps_updates.push((idx, cfg.fps));
            }
        }
        if any_igpu && has_chr {
            let _ = self.ensure_igpu_ready();
        }
        self.save_settings();
        self.save_config();
        let igpu_cnt = self.configs.values().filter(|c| c.use_igpu).count();
        Ok((
            format!(
                "✅ 已套用自訂方案「{}」（內顯 {} 台、純淨Chromium={}、共享池={}；重開視窗生效 GPU/顯存設定）",
                p.name,
                igpu_cnt,
                if self.settings.use_chromium { "開" } else { "關" },
                if self.settings.shared_gpu_pool { "開" } else { "關" }
            ),
            fps_updates,
        ))
    }

    /// 一鍵套用 4 套開箱傻瓜預設（dual_gpu / junk_single_gpu / low_ram / high_spec）
    pub fn apply_builtin_preset(
        &mut self,
        preset_id: &str,
        hw: &winapi::HardwareProfile,
        igpu_ratio_pct: Option<u8>,
    ) -> Result<(String, Vec<(u16, u16)>), String> {
        let has_chr = self.has_bundled_chromium();
        let mut sorted_ids: Vec<u16> = self.configs.keys().copied().collect();
        sorted_ids.sort();
        let total = sorted_ids.len();

        let msg = match preset_id {
            "dual_gpu" => {
                self.settings.use_chromium = has_chr;
                self.settings.shared_gpu_pool = false;
                self.settings.block_trackers = true;
                self.settings.shared_cache = true;
                self.settings.auto_bg_fps = true;
                self.settings.bg_fps = 2;
                self.settings.mute_audio = true;
                let ratio = igpu_ratio_pct.unwrap_or(60).min(100) as usize;
                if hw.dual_gpu_ready && has_chr {
                    let _ = self.ensure_igpu_ready();
                    let igpu_cnt = ((total * ratio) + 50) / 100;
                    for (pos, idx) in sorted_ids.iter().enumerate() {
                        if let Some(c) = self.configs.get_mut(idx) {
                            c.fps = 10;
                            c.low_dpr = true;
                            c.use_igpu = pos < igpu_cnt;
                        }
                    }
                    format!(
                        "⚖️ 已套用「雙卡分流」：前 {} 台（{}%）自動導流至 {}（已自動寫入 Windows 省電內顯偏好），其餘 {} 台留給 {}，全體 10 FPS＋低顯存！（重開各台生效）",
                        igpu_cnt,
                        ratio,
                        hw.igpu_name,
                        total.saturating_sub(igpu_cnt),
                        hw.dgpu_name
                    )
                } else {
                    for idx in &sorted_ids {
                        if let Some(c) = self.configs.get_mut(idx) {
                            c.fps = 10;
                            c.low_dpr = true;
                            c.use_igpu = false;
                        }
                    }
                    "ℹ️ 本機未偵測到獨立雙顯卡（或尚未安裝純淨 Chromium），已安全套用「單卡全體 10 FPS＋1.0x 低顯存」最佳化！".to_string()
                }
            }
            "junk_single_gpu" => {
                self.settings.use_chromium = has_chr;
                self.settings.shared_gpu_pool = false;
                self.settings.block_trackers = true;
                self.settings.shared_cache = true;
                self.settings.auto_bg_fps = true;
                self.settings.bg_fps = 2;
                self.settings.mute_audio = true;
                for idx in &sorted_ids {
                    if let Some(c) = self.configs.get_mut(idx) {
                        c.fps = 10;
                        c.low_dpr = true;
                        c.use_igpu = false;
                    }
                }
                "🧱 已套用「洋垃圾單卡多開」：純淨 Chromium＋全體 1.0x 低顯存＋10 FPS＋背景 2F，把顯存壓到最低防黑屏！（重開各台生效）".to_string()
            }
            "low_ram" => {
                self.settings.use_chromium = has_chr;
                self.settings.shared_gpu_pool = has_chr;
                self.settings.block_trackers = true;
                self.settings.shared_cache = true;
                self.settings.auto_bg_fps = true;
                self.settings.bg_fps = 1;
                self.settings.mute_audio = true;
                for idx in &sorted_ids {
                    if let Some(c) = self.configs.get_mut(idx) {
                        c.fps = 10;
                        c.low_dpr = true;
                        c.use_igpu = false;
                    }
                }
                "🪶 已套用「低配省記憶體」：開啟共享GPU池(5台1GPU)＋全體 1.0x 低顯存＋10 FPS＋背景 1F，立省約 35% 記憶體！（重開各台生效）".to_string()
            }
            "high_spec" => {
                self.settings.use_chromium = has_chr;
                self.settings.shared_gpu_pool = false;
                self.settings.block_trackers = true;
                self.settings.shared_cache = true;
                self.settings.auto_bg_fps = true;
                self.settings.bg_fps = 3;
                self.settings.mute_audio = true;
                for idx in &sorted_ids {
                    if let Some(c) = self.configs.get_mut(idx) {
                        c.fps = 15;
                        c.low_dpr = false;
                        c.use_igpu = false;
                    }
                }
                "🚀 已套用「高配獨顯流暢」：全體獨顯＋15 FPS＋原生清晰度＋背景 3F！（重開各台生效）".to_string()
            }
            _ => return Err(format!("未知的內建方案: {}", preset_id)),
        };

        self.save_settings();
        self.save_config();
        let fps_updates: Vec<(u16, u16)> = self.configs.iter().map(|(&k, c)| (k, c.fps)).collect();
        Ok((msg, fps_updates))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preset_save_apply_preserves_personal_fields() {
        let tmp = std::env::temp_dir().join(format!("fufu_preset_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut mgr = BrowserManager::load(tmp.clone());
        mgr.configs.insert(
            1,
            InstanceConfig {
                idx: 1,
                note: "測試一號".into(),
                ld_ip: "10.0.0.1".into(),
                wan: 1,
                custom_proxy: "socks5://1.2.3.4:1080".into(),
                fps: 10,
                low_dpr: true,
                use_igpu: true,
                url: "https://example.com".into(),
            },
        );
        mgr.settings.sync_groups = vec![SyncGroup {
            name: "我的最愛".into(),
            ids: vec![1, 2, 3],
        }];
        mgr.settings.listen_lan = true;
        mgr.settings.layout_mode = "full".into();

        let saved = mgr.save_current_as_preset("雙顯卡特調", "內顯+獨顯分流").unwrap();
        let json_str = serde_json::to_string(&saved).unwrap();
        // 匯出 JSON 絕不應包含個人代理或分組資訊
        assert!(!json_str.contains("socks5://1.2.3.4:1080"));
        assert!(!json_str.contains("我的最愛"));

        // 改亂效能設定後套回方案，確認個人欄位完全保留
        mgr.settings.layout_mode = "ld_1to1".into();
        mgr.configs.get_mut(&1).unwrap().fps = 30;
        mgr.configs.get_mut(&1).unwrap().use_igpu = false;

        let (_msg, updates) = mgr.apply_saved_preset("雙顯卡特調").unwrap();
        assert_eq!(mgr.settings.layout_mode, "full");
        assert!(mgr.settings.listen_lan);
        assert_eq!(mgr.settings.sync_groups[0].name, "我的最愛");
        assert_eq!(mgr.configs[&1].note, "測試一號");
        assert_eq!(mgr.configs[&1].custom_proxy, "socks5://1.2.3.4:1080");
        assert_eq!(mgr.configs[&1].fps, 10);
        assert!(mgr.configs[&1].use_igpu);
        assert!(updates.contains(&(1, 10)));

        let _ = fs::remove_dir_all(&tmp);
    }
}
