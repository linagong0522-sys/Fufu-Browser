use crate::cdp::CdpPool;
use crate::scripts::ScriptRunner;
use crate::winapi;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};

const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedStep {
    pub kind: String, // "tap" | "swipe"
    pub dt_ms: u64,
    pub fx: f64,
    pub fy: f64,
    #[serde(default)]
    pub fx1: f64,
    #[serde(default)]
    pub fy1: f64,
    #[serde(default)]
    pub fx2: f64,
    #[serde(default)]
    pub fy2: f64,
    #[serde(default)]
    pub node_name: String,
    #[serde(default)]
    pub node_text: String,
    #[serde(default)]
    pub node_path: String,
    #[serde(default)]
    pub top_popup: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiConfig {
    pub api_key: String,
    pub model: String,
}

struct RecSession {
    recording: bool,
    last_ts_ms: u64,
    steps: Vec<RecordedStep>,
    last_file: String,
}

pub struct Recorder {
    pub base_dir: PathBuf,
    sessions: Mutex<HashMap<u16, RecSession>>,
    replay_cancels: Arc<Mutex<HashMap<u16, Arc<AtomicBool>>>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Recorder {
    pub fn new(base_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(base_dir.join("recordings"));
        let _ = fs::create_dir_all(base_dir.join("recorded_scripts"));
        Self {
            base_dir,
            sessions: Mutex::new(HashMap::new()),
            replay_cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn load_ai_config(&self) -> AiConfig {
        let p = self.base_dir.join("fufu_ai_config.json");
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(mut cfg) = serde_json::from_str::<AiConfig>(&raw) {
                cfg.api_key = winapi::dpapi_decrypt(&cfg.api_key);
                return cfg;
            }
        }
        AiConfig {
            api_key: String::new(),
            model: "gemini-2.5-flash".to_string(),
        }
    }

    pub fn save_ai_config(&self, api_key: Option<String>, model: Option<String>) -> AiConfig {
        let mut cur = self.load_ai_config();
        if let Some(k) = api_key {
            let trimmed = k.trim().to_string();
            if trimmed != "__KEEP__" {
                cur.api_key = trimmed;
            }
        }
        if let Some(m) = model {
            if !m.trim().is_empty() {
                cur.model = m.trim().to_string();
            }
        }
        let stored = AiConfig {
            api_key: winapi::dpapi_encrypt(&cur.api_key).unwrap_or_else(|_| cur.api_key.clone()),
            model: cur.model.clone(),
        };
        let p = self.base_dir.join("fufu_ai_config.json");
        if let Ok(txt) = serde_json::to_string_pretty(&stored) {
            let _ = winapi::atomic_write(&p, txt.as_bytes());
        }
        cur
    }

    /// 供「📼 雷電 .record 一鍵語意轉譯器」匯入自動抓到的 FairyGUI 語意步驟，立即就能生成正式防彈教本！
    pub async fn import_steps(&self, idx: u16, steps: Vec<RecordedStep>) -> String {
        let mut file_path = String::new();
        if !steps.is_empty() {
            let fname = format!("transcribe-{:03}-{}.json", idx, now_ms() / 1000);
            let fpath = self.base_dir.join("recordings").join(&fname);
            if let Ok(txt) = serde_json::to_string_pretty(&steps) {
                if winapi::atomic_write(&fpath, txt.as_bytes()).is_ok() {
                    file_path = fpath.to_string_lossy().to_string();
                }
            }
        }
        let mut map = self.sessions.lock().await;
        map.insert(
            idx,
            RecSession {
                recording: false,
                last_ts_ms: now_ms(),
                steps,
                last_file: file_path.clone(),
            },
        );
        file_path
    }

    pub async fn start(&self, idx: u16) {
        let mut map = self.sessions.lock().await;
        map.insert(
            idx,
            RecSession {
                recording: true,
                last_ts_ms: now_ms(),
                steps: Vec::new(),
                last_file: String::new(),
            },
        );
    }

    pub async fn stop(&self, idx: u16) -> Value {
        let mut map = self.sessions.lock().await;
        if let Some(s) = map.get_mut(&idx) {
            s.recording = false;
            if !s.steps.is_empty() {
                let fname = format!("rec-{:03}-{}.json", idx, now_ms() / 1000);
                let fpath = self.base_dir.join("recordings").join(&fname);
                if let Ok(txt) = serde_json::to_string_pretty(&s.steps) {
                    let _ = fs::write(&fpath, txt);
                    s.last_file = fpath.to_string_lossy().to_string();
                }
            }
            return json!({
                "ok": true,
                "recording": false,
                "count": s.steps.len(),
                "file": s.last_file,
                "steps": s.steps
            });
        }
        json!({"ok": true, "recording": false, "count": 0, "steps": []})
    }

    pub async fn state(&self, idx: u16) -> Value {
        let map = self.sessions.lock().await;
        if let Some(s) = map.get(&idx) {
            json!({
                "recording": s.recording,
                "count": s.steps.len(),
                "file": s.last_file,
                "steps": s.steps
            })
        } else {
            json!({"recording": false, "count": 0, "file": "", "steps": []})
        }
    }

    pub async fn push_event(
        &self,
        cdp: &Arc<CdpPool>,
        idx: u16,
        kind: String,
        fx: f64,
        fy: f64,
        fx1: f64,
        fy1: f64,
        fx2: f64,
        fy2: f64,
    ) -> Value {
        let is_rec = {
            let map = self.sessions.lock().await;
            map.get(&idx).map(|s| s.recording).unwrap_or(false)
        };
        if !is_rec {
            return json!({"recorded": false});
        }

        // 點擊當下順手對該台遊戲 iframe 做 10ms FairyGUI 語意探針！
        let hit = if kind == "tap" {
            cdp.hit_test_fgui(19200 + idx, fx, fy).await
        } else {
            json!({})
        };

        let mut map = self.sessions.lock().await;
        if let Some(s) = map.get_mut(&idx) {
            if !s.recording {
                return json!({"recorded": false});
            }
            let now = now_ms();
            let dt = now.saturating_sub(s.last_ts_ms).clamp(150, 15000);
            s.last_ts_ms = now;
            let step = RecordedStep {
                kind,
                dt_ms: if s.steps.is_empty() { 0 } else { dt },
                fx: (fx * 10000.0).round() / 10000.0,
                fy: (fy * 10000.0).round() / 10000.0,
                fx1: (fx1 * 10000.0).round() / 10000.0,
                fy1: (fy1 * 10000.0).round() / 10000.0,
                fx2: (fx2 * 10000.0).round() / 10000.0,
                fy2: (fy2 * 10000.0).round() / 10000.0,
                node_name: hit.get("node_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                node_text: hit.get("node_text").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                node_path: hit.get("node_path").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                top_popup: hit.get("top_popup").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            };
            s.steps.push(step.clone());
            return json!({"recorded": true, "count": s.steps.len(), "step": step});
        }
        json!({"recorded": false})
    }

    pub async fn stop_replay(&self, idx: u16) -> bool {
        let mut map = self.replay_cancels.lock().await;
        if let Some(flag) = map.remove(&idx) {
            flag.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    pub async fn smart_replay(&self, cdp: Arc<CdpPool>, idx: u16, loops: u16) -> Result<usize, String> {
        let steps = {
            let map = self.sessions.lock().await;
            map.get(&idx)
                .map(|s| s.steps.clone())
                .unwrap_or_default()
        };
        if steps.is_empty() {
            return Err("這台還沒有錄製步驟，請先按「🔴 開始錄製」操作一遍！".to_string());
        }
        let _ = self.stop_replay(idx).await;
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut cm = self.replay_cancels.lock().await;
            cm.insert(idx, cancel.clone());
        }
        let count = steps.len();
        let loops = loops.clamp(1, 50);
        let cancels_ref = self.replay_cancels.clone();
        tokio::spawn(async move {
            let port = 19200 + idx;
            'outer: for _ in 0..loops {
                for (i, st) in steps.iter().enumerate() {
                    if cancel.load(Ordering::SeqCst) {
                        break 'outer;
                    }
                    if i > 0 {
                        let mut rem = st.dt_ms.clamp(250, 4000);
                        while rem > 0 {
                            if cancel.load(Ordering::SeqCst) {
                                break 'outer;
                            }
                            let step = rem.min(100);
                            sleep(Duration::from_millis(step)).await;
                            rem -= step;
                        }
                    }
                    if cancel.load(Ordering::SeqCst) {
                        break 'outer;
                    }
                    if st.kind == "swipe" {
                        let _ = cdp.swipe_game_ratio(port, st.fx1, st.fy1, st.fx2, st.fy2).await;
                    } else {
                        // 全部統一在遊戲 iframe 座標系下運作（自動計入 iframe_top 偏移，雙模式 0 誤差！）
                        let (tx, ty) = match cdp.find_node_ratio(port, &st.node_name, &st.node_text).await {
                            Some(pt) => pt,
                            None => (st.fx, st.fy),
                        };
                        let _ = cdp.tap_game_ratio(port, tx, ty).await;
                    }
                }
                sleep(Duration::from_millis(600)).await;
            }
            let mut cm = cancels_ref.lock().await;
            if let Some(cur) = cm.get(&idx) {
                if Arc::ptr_eq(cur, &cancel) {
                    cm.remove(&idx);
                }
            }
        });
        Ok(count)
    }

    pub async fn generate_ai_script(
        &self,
        idx: u16,
        name: String,
        intent: String,
        mode: String,
    ) -> Result<Value, String> {
        let rec_file = {
            let mut map = self.sessions.lock().await;
            let s = map
                .get_mut(&idx)
                .ok_or_else(|| "找不到這台的錄製紀錄，請先錄製步驟！".to_string())?;
            if s.steps.is_empty() {
                return Err("錄製步驟為空！".to_string());
            }
            s.recording = false;
            if s.last_file.is_empty() {
                let fname = format!("rec-{:03}-{}.json", idx, now_ms() / 1000);
                let fpath = self.base_dir.join("recordings").join(&fname);
                let txt = serde_json::to_string_pretty(&s.steps).map_err(|e| e.to_string())?;
                fs::write(&fpath, txt).map_err(|e| e.to_string())?;
                s.last_file = fpath.to_string_lossy().to_string();
            }
            s.last_file.clone()
        };

        let gen_py = self.base_dir.join("ai_script_gen.py");
        let py = ScriptRunner::detect_python();
        let ai_cfg = self.load_ai_config();
        let out = Command::new(py)
            .creation_flags(CREATE_NO_WINDOW)
            .arg(&gen_py)
            .args([
                "--rec-file",
                &rec_file,
                "--name",
                &name,
                "--intent",
                &intent,
                "--mode",
                &mode,
            ])
            .env("PYTHONIOENCODING", "utf-8")
            .env("FUFU_GEMINI_KEY", ai_cfg.api_key)
            .env("FUFU_GEMINI_MODEL", ai_cfg.model)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| format!("啟動 AI 生成器失敗: {}", e))?;

        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
            Ok(v)
        } else {
            Err(format!("AI 生成異常: {} {}", stdout, stderr))
        }
    }
}
