use crate::winapi;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex;

const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn external_scripts_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("FUFU_SCRIPTS_DIR") {
        let p = PathBuf::from(dir.trim());
        if p.exists() {
            return Some(p);
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptParam {
    pub key: String,
    pub label: String,
    pub default: Value,
    #[serde(default)]
    pub is_int: bool,
    #[serde(default)]
    pub is_text: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptDef {
    pub id: usize,
    pub name: String,
    pub desc: String,
    pub script_type: String,
    pub script_path: String,
    pub args_template: String,
    pub read_args: String,
    pub params: Vec<ScriptParam>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunningScriptSummary {
    pub idx: u16,
    pub script_name: String,
    pub running: bool,
    pub paused: bool,
    pub state: String,
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
    pub lines_count: usize,
}

struct TaskRecord {
    script_name: String,
    running: bool,
    paused: bool,
    /// 串行化 pause / resume / stop，避免 suspend 與 resume 逆序執行。
    op: Arc<Mutex<()>>,
    /// 暫停當下實際凍結的 pid 清單；續跑只解凍同一批，不用重新推導（避免樹斷鏈／PID 重用）。
    suspended_pids: Vec<u32>,
    exit_code: Option<i32>,
    pid: Option<u32>,
    logs: VecDeque<String>,
}

pub struct ScriptRunner {
    pub base_dir: PathBuf,
    tasks: Mutex<HashMap<u16, Arc<Mutex<TaskRecord>>>>,
    /// 每台一把「啟動鎖」，涵蓋 stop→spawn→insert，避免連點同台雙開 python。
    starts: Mutex<HashMap<u16, Arc<Mutex<()>>>>,
}

impl ScriptRunner {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            tasks: Mutex::new(HashMap::new()),
            starts: Mutex::new(HashMap::new()),
        }
    }

    pub fn detect_python() -> String {
        if let Ok(p) = std::env::var("FUFU_PYTHON") {
            let trimmed = p.trim();
            if !trimmed.is_empty() && Path::new(trimmed).exists() {
                return trimmed.to_string();
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            for ver in ["Python313", "Python312", "Python311", "Python310"] {
                let p = PathBuf::from(&local)
                    .join("Programs")
                    .join("Python")
                    .join(ver)
                    .join("python.exe");
                if p.exists() {
                    return p.to_string_lossy().to_string();
                }
            }
        }
        "python".to_string()
    }

    fn stable_ai_id(stem: &str) -> usize {
        // 穩定 FNV-1a 雜湊，避免增刪 AI 教本時 ID 位移導致跑錯腳本
        let mut h: u64 = 0xcbf29ce484222325;
        for b in stem.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        10000 + (h as usize % 89000)
    }

    pub fn load_scripts(&self) -> Vec<ScriptDef> {
        let mut out = Vec::new();

        // 0. 優先載入「✨ AI 意圖錄製」生成的自訂教本（放在選單最上方方便一鍵執行！）
        let rec_dir = self.base_dir.join("recorded_scripts");
        if let Ok(entries) = fs::read_dir(&rec_dir) {
            let mut metas: Vec<(String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("py") {
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
                    metas.push((stem, p));
                }
            }
            metas.sort_by(|a, b| a.0.cmp(&b.0));
            for (stem, py_path) in metas {
                let meta_path = rec_dir.join(format!("{}.meta.json", stem));
                let mut title = format!("✨ [AI錄製] {}", stem);
                let mut desc = "由芙芙 AI 意圖錄製器生成的防彈教本".to_string();
                if let Ok(raw) = fs::read_to_string(&meta_path) {
                    if let Ok(mv) = serde_json::from_str::<Value>(&raw) {
                        if let Some(nm) = mv.get("name").and_then(|x| x.as_str()) {
                            title = format!("✨ [AI錄製] {}", nm);
                        }
                        let intent = mv.get("intent").and_then(|x| x.as_str()).unwrap_or("");
                        let mode = mv.get("mode").and_then(|x| x.as_str()).unwrap_or("");
                        if !intent.is_empty() {
                            desc = format!("[{}] {}", mode, intent);
                        }
                    }
                }
                out.push(ScriptDef {
                    id: Self::stable_ai_id(&stem),
                    name: title,
                    desc,
                    script_type: "python".to_string(),
                    script_path: py_path.to_string_lossy().to_string(),
                    args_template: "--idx {n} --loops {loops} --sleep {sleep}".to_string(),
                    read_args: String::new(),
                    params: vec![
                        ScriptParam {
                            key: "loops".to_string(),
                            label: "重複次數".to_string(),
                            default: Value::from(1),
                            is_int: true,
                            is_text: false,
                        },
                        ScriptParam {
                            key: "sleep".to_string(),
                            label: "間隔倍率".to_string(),
                            default: Value::from("1.0"),
                            is_int: false,
                            is_text: true,
                        },
                    ],
                });
            }
        }

        // 1. 選用載入外部自動化腳本目錄 config.json（可透過 FUFU_SCRIPTS_DIR 或 ./scripts/config.json 掛載）
        let ext_dir = external_scripts_dir().unwrap_or_else(|| self.base_dir.join("scripts"));
        let ext_cfg = ext_dir.join("config.json");
        let raw = match fs::read_to_string(&ext_cfg) {
            Ok(s) => s,
            Err(_) => return out,
        };
        let v: Value = match serde_json::from_str(&raw) {
            Ok(x) => x,
            Err(_) => return out,
        };
        let arr = match v.get("scripts").and_then(|x| x.as_array()) {
            Some(a) => a,
            None => return out,
        };

        for (i, item) in arr.iter().enumerate() {
            if item.get("disabled").and_then(|x| x.as_bool()).unwrap_or(false) {
                continue;
            }
            let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let desc = item.get("desc").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let script_type = item
                .get("type")
                .and_then(|x| x.as_str())
                .unwrap_or("python")
                .to_string();
            let raw_script = item.get("script").and_then(|x| x.as_str()).unwrap_or("");
            let script_path = if Path::new(raw_script).is_absolute() {
                raw_script.to_string()
            } else {
                ext_dir
                    .join(raw_script)
                    .to_string_lossy()
                    .to_string()
            };
            let args_template = item.get("args").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let read_args = item
                .get("readArgs")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();

            let mut params = Vec::new();
            if let Some(parr) = item.get("params").and_then(|x| x.as_array()) {
                for p in parr {
                    let key = p.get("key").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    if key.is_empty() {
                        continue;
                    }
                    let label = p.get("label").and_then(|x| x.as_str()).unwrap_or(&key).to_string();
                    let default = p.get("default").cloned().unwrap_or(Value::String(String::new()));
                    let is_int = p.get("int").and_then(|x| x.as_bool()).unwrap_or(false);
                    let is_text = p.get("text").and_then(|x| x.as_bool()).unwrap_or(false);
                    params.push(ScriptParam {
                        key,
                        label,
                        default,
                        is_int,
                        is_text,
                    });
                }
            }

            out.push(ScriptDef {
                id: i,
                name,
                desc,
                script_type,
                script_path,
                args_template,
                read_args,
                params,
            });
        }
        out
    }

    fn split_args(cmd: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut cur = String::new();
        let mut in_quote = false;
        let mut quote_ch = '"';
        for ch in cmd.chars() {
            if in_quote {
                if ch == quote_ch {
                    in_quote = false;
                } else {
                    cur.push(ch);
                }
            } else if ch == '"' || ch == '\'' {
                in_quote = true;
                quote_ch = ch;
            } else if ch.is_whitespace() {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(ch);
            }
        }
        if !cur.is_empty() {
            args.push(cur);
        }
        args
    }

    /// 先將命令列模板切分為獨立 token，再在每個 token 內部替換參數值，徹底杜絕空白夾帶旗標的 CLI 參數注入！
    fn render_args(
        tpl: &str,
        extra: &str,
        idx: u16,
        param_vals: &HashMap<String, String>,
        defaults: &[ScriptParam],
    ) -> Vec<String> {
        let combined = if extra.trim().is_empty() {
            tpl.to_string()
        } else {
            format!("{} {}", tpl, extra)
        };
        let tokens = Self::split_args(&combined);
        let n_str = idx.to_string();
        let idx_str = format!("{:03}", idx);

        // 整理合法參數值（過濾換行與控制字元，整數型參數嚴格檢驗）
        let mut resolved: HashMap<String, String> = HashMap::new();
        for p in defaults {
            let raw_val = param_vals.get(&p.key).cloned().unwrap_or_else(|| match &p.default {
                Value::String(st) => st.clone(),
                Value::Number(num) => num.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => String::new(),
            });
            let clean = if p.is_int {
                raw_val
                    .trim()
                    .parse::<i64>()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|_| "0".to_string())
            } else {
                raw_val.replace(['\r', '\n', '\0'], "")
            };
            resolved.insert(p.key.clone(), clean);
        }

        let mut out = Vec::with_capacity(tokens.len());
        for mut tok in tokens {
            tok = tok
                .replace("{n}", &n_str)
                .replace("{idx}", &idx_str)
                .replace("{tag}", &idx_str);
            for (k, v) in &resolved {
                tok = tok.replace(&format!("{{{}}}", k), v);
            }
            out.push(tok);
        }
        out
    }

    pub async fn stop_for_idx(&self, idx: u16) -> bool {
        let rec_opt = {
            let map = self.tasks.lock().await;
            map.get(&idx).cloned()
        };
        let Some(rec) = rec_opt else { return false };
        let op = { rec.lock().await.op.clone() };
        let _guard = op.lock().await;
        let (pid_opt, suspended) = {
            let mut g = rec.lock().await;
            g.running = false;
            g.paused = false;
            g.logs.push_back("[芙芙控台] 已發送停止指令".to_string());
            (g.pid.take(), std::mem::take(&mut g.suspended_pids))
        };
        if let Some(pid) = pid_opt {
            let suspended_c = suspended.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let killed = winapi::kill_script_process_tree(pid);
                // 只有根樹完全殺不到（例如根已死）時，才對暫停清單補刀；
                // 根樹已成功終止時那些 PID 已釋放，再 terminate 反而可能誤殺被重用的 PID。
                if killed == 0 && !suspended_c.is_empty() {
                    let _ = winapi::terminate_pids(&suspended_c);
                }
            })
            .await;
            return true;
        }
        if !suspended.is_empty() {
            // 根 pid 已被其他路徑取走，但仍有凍結中的子行程：直接收掉。
            let _ = tokio::task::spawn_blocking(move || winapi::terminate_pids(&suspended)).await;
            return true;
        }
        false
    }

    /// ⏸ 凍結腳本行程樹：不結束、不重置，回來按「繼續」就從原本這一行接著跑。
    pub async fn pause_for_idx(&self, idx: u16) -> bool {
        let rec_opt = {
            let map = self.tasks.lock().await;
            map.get(&idx).cloned()
        };
        let Some(rec) = rec_opt else { return false };
        let op = { rec.lock().await.op.clone() };
        let _guard = op.lock().await;

        let pid_opt = {
            let g = rec.lock().await;
            if !g.running {
                return false;
            }
            if g.paused {
                return true;
            }
            g.pid
        };
        let Some(pid) = pid_opt else {
            let mut g = rec.lock().await;
            g.logs.push_back("[芙芙控台] ⚠️ 無法暫停：找不到行程 PID".to_string());
            return false;
        };

        let pids = tokio::task::spawn_blocking(move || winapi::suspend_script_process_tree(pid))
            .await
            .unwrap_or_default();
        // 根行程一定要凍結成功；只凍到子行程不算成功，否則會留下半執行狀態。
        if !pids.contains(&pid) {
            if !pids.is_empty() {
                let rollback = pids.clone();
                let _ = tokio::task::spawn_blocking(move || winapi::resume_script_process_tree(&rollback)).await;
            }
            let mut g = rec.lock().await;
            g.logs.push_back("[芙芙控台] ⚠️ 暫停失敗（行程可能已結束或被系統擋下）".to_string());
            return false;
        }

        let mut g = rec.lock().await;
        if !g.running {
            drop(g);
            let rollback = pids.clone();
            let _ = tokio::task::spawn_blocking(move || winapi::resume_script_process_tree(&rollback)).await;
            return false;
        }
        g.paused = true;
        g.suspended_pids = pids;
        g.logs.push_back("[芙芙控台] ⏸ 已暫停（行程凍結，狀態保留）".to_string());
        true
    }

    /// ▶ 解凍腳本行程樹，從暫停當下的位置繼續執行。
    pub async fn resume_for_idx(&self, idx: u16) -> bool {
        let rec_opt = {
            let map = self.tasks.lock().await;
            map.get(&idx).cloned()
        };
        let Some(rec) = rec_opt else { return false };
        let op = { rec.lock().await.op.clone() };
        let _guard = op.lock().await;

        let pids = {
            let g = rec.lock().await;
            if !g.running || !g.paused {
                return false;
            }
            if g.suspended_pids.is_empty() {
                g.pid.map(|p| vec![p]).unwrap_or_default()
            } else {
                g.suspended_pids.clone()
            }
        };
        if pids.is_empty() {
            let mut g = rec.lock().await;
            g.logs.push_back("[芙芙控台] ⚠️ 繼續失敗：找不到已凍結的行程".to_string());
            return false;
        }

        let resumed = tokio::task::spawn_blocking(move || winapi::resume_script_process_tree(&pids))
            .await
            .unwrap_or_default();
        if resumed.is_empty() {
            let mut g = rec.lock().await;
            g.logs.push_back("[芙芙控台] ⚠️ 繼續失敗（會不會是被系統擋下？）".to_string());
            return false;
        }

        let mut g = rec.lock().await;
        // 只移除真的解凍成功的 pid；部分失敗時保留 paused，下一次繼續可以重試剩下的。
        g.suspended_pids.retain(|p| !resumed.contains(p));
        if g.suspended_pids.is_empty() {
            g.paused = false;
            g.logs.push_back("[芙芙控台] ▶ 已繼續執行（從暫停位置接續）".to_string());
            true
        } else {
            let left = g.suspended_pids.len();
            g.logs.push_back(format!("[芙芙控台] ⚠️ 部分繼續：仍有 {} 個子行程未解凍", left));
            false
        }
    }

    /// 查詢單台腳本狀態 (running, paused, script_name)；供統一暫停／續跑 API 與掛件使用。
    pub async fn state(&self, idx: u16) -> (bool, bool, String) {
        let rec_opt = {
            let map = self.tasks.lock().await;
            map.get(&idx).cloned()
        };
        if let Some(rec) = rec_opt {
            let g = rec.lock().await;
            (g.running, g.paused, g.script_name.clone())
        } else {
            (false, false, String::new())
        }
    }

    pub async fn stop_all(&self) -> Vec<u16> {
        let ids: Vec<u16> = {
            let map = self.tasks.lock().await;
            map.keys().copied().collect()
        };
        let mut stopped = Vec::new();
        for idx in ids {
            if self.stop_for_idx(idx).await {
                stopped.push(idx);
            }
        }
        stopped
    }

    pub async fn run_script(
        &self,
        idx: u16,
        script_id: usize,
        param_vals: HashMap<String, String>,
        read_only: bool,
    ) -> Result<String, String> {
        // 同台啟動序列化：兩支請求同時 stop→spawn 時，不會各自看到 pid=None 就雙開。
        let start_lock = {
            let mut map = self.starts.lock().await;
            map.entry(idx)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _start_guard = start_lock.lock().await;

        let defs = self.load_scripts();
        let def = defs
            .into_iter()
            .find(|d| d.id == script_id)
            .ok_or_else(|| format!("找不到教本 ID={}", script_id))?;

        // 先停止該台舊腳本
        let _ = self.stop_for_idx(idx).await;

        let extra = if read_only { &def.read_args } else { "" };
        let parsed_args = Self::render_args(&def.args_template, extra, idx, &param_vals, &def.params);
        let manifest_path = self.base_dir.join("manifest_poc.json");

        let mut cmd = if def.script_type.eq_ignore_ascii_case("powershell") {
            let mut c = Command::new("powershell");
            c.creation_flags(CREATE_NO_WINDOW);
            c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &def.script_path]);
            c.args(&parsed_args);
            c
        } else {
            let py = Self::detect_python();
            let mut c = Command::new(py);
            c.creation_flags(CREATE_NO_WINDOW);
            c.arg("-u").arg(&def.script_path);
            c.args(&parsed_args);
            c
        };

        if let Some(parent) = Path::new(&def.script_path).parent() {
            cmd.current_dir(parent);
        }
        cmd.env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUNBUFFERED", "1")
            .env("FUFU_MANIFEST", manifest_path.to_string_lossy().to_string())
            .env("DSH_CDP_PORT", (19200 + idx).to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("無法啟動教本 {}: {}", def.name, e))?;
        let pid = child.id();
        // 綁進 kill-on-close Job Object：主程式崩潰／被強制關閉時，OS 會連同凍結中的腳本一起收掉，
        // 不會留下永遠 suspended 的孤兒 python。
        if let Some(p) = pid {
            winapi::assign_pid_to_kill_job(p);
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let mut init_logs = VecDeque::with_capacity(200);
        init_logs.push_back(format!(
            "[芙芙控台] 啟動教本：{} (台號 #{:03}, PID={:?})",
            def.name, idx, pid
        ));
        // 不把參數值寫進訪客可讀的日誌；避免帳號／token／代理密碼外洩。
        init_logs.push_back("[芙芙控台] 參數：已隱藏（安全）".to_string());

        let rec = Arc::new(Mutex::new(TaskRecord {
            script_name: def.name.clone(),
            running: true,
            paused: false,
            op: Arc::new(Mutex::new(())),
            suspended_pids: Vec::new(),
            exit_code: None,
            pid,
            logs: init_logs,
        }));

        {
            let mut map = self.tasks.lock().await;
            map.insert(idx, rec.clone());
        }

        // 背景串流 stdout
        if let Some(out) = stdout {
            let r = rec.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut g = r.lock().await;
                    if g.logs.len() >= 180 {
                        g.logs.pop_front();
                    }
                    g.logs.push_back(line);
                }
            });
        }
        // 背景串流 stderr
        if let Some(err) = stderr {
            let r = rec.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut g = r.lock().await;
                    if g.logs.len() >= 180 {
                        g.logs.pop_front();
                    }
                    g.logs.push_back(format!("[ERR] {}", line));
                }
            });
        }
        // 等待行程結束更新狀態
        let r_wait = rec.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let code = status.ok().and_then(|s| s.code());
            let mut g = r_wait.lock().await;
            g.running = false;
            g.paused = false;
            g.exit_code = code;
            g.pid = None;
            g.logs.push_back(format!("[芙芙控台] 教本已結束 (exit={:?})", code));
        });

        Ok(format!("#{:03} 已啟動「{}」", idx, def.name))
    }

    pub async fn summaries(&self) -> Vec<RunningScriptSummary> {
        // 先複製清單再放掉全域 map 鎖，避免持鎖跨 await 逐台取 record。
        let recs: Vec<(u16, Arc<Mutex<TaskRecord>>)> = {
            let map = self.tasks.lock().await;
            map.iter().map(|(&k, v)| (k, v.clone())).collect()
        };
        let mut out = Vec::new();
        for (idx, rec) in recs {
            let g = rec.lock().await;
            out.push(RunningScriptSummary {
                idx,
                script_name: g.script_name.clone(),
                running: g.running,
                paused: g.paused,
                state: if !g.running {
                    "stopped".to_string()
                } else if g.paused {
                    "paused".to_string()
                } else {
                    "running".to_string()
                },
                exit_code: g.exit_code,
                pid: g.pid,
                lines_count: g.logs.len(),
            });
        }
        out.sort_by_key(|x| x.idx);
        out
    }

    /// 超輕量檢查指定台號是否正在跑自動化腳本（零 log clone，供每秒高頻狀態查詢專用！）
    pub async fn is_running(&self, idx: u16) -> bool {
        let rec_opt = {
            let map = self.tasks.lock().await;
            map.get(&idx).cloned()
        };
        if let Some(rec) = rec_opt {
            rec.lock().await.running
        } else {
            false
        }
    }

    pub async fn get_log(&self, idx: u16) -> Value {
        let rec_opt = {
            let map = self.tasks.lock().await;
            map.get(&idx).cloned()
        };
        if let Some(rec) = rec_opt {
            let g = rec.lock().await;
            let lines: Vec<String> = g.logs.iter().cloned().collect();
            serde_json::json!({
                "has_task": true,
                "script_name": g.script_name,
                "running": g.running,
                "paused": g.paused,
                "state": if !g.running { "stopped" } else if g.paused { "paused" } else { "running" },
                "exit_code": g.exit_code,
                "pid": g.pid,
                "lines": lines
            })
        } else {
            serde_json::json!({
                "has_task": false,
                "running": false,
                "lines": []
            })
        }
    }
}
