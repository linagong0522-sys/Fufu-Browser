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
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
    pub lines_count: usize,
}

struct TaskRecord {
    script_name: String,
    running: bool,
    exit_code: Option<i32>,
    pid: Option<u32>,
    logs: VecDeque<String>,
}

pub struct ScriptRunner {
    pub base_dir: PathBuf,
    tasks: Mutex<HashMap<u16, Arc<Mutex<TaskRecord>>>>,
}

impl ScriptRunner {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            tasks: Mutex::new(HashMap::new()),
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
        if let Some(rec) = rec_opt {
            let pid_opt = {
                let mut g = rec.lock().await;
                g.running = false;
                g.logs.push_back("[芙芙控台] 已發送停止指令".to_string());
                g.pid.take()
            };
            if let Some(pid) = pid_opt {
                let _ = tokio::task::spawn_blocking(move || winapi::kill_script_process_tree(pid)).await;
                return true;
            }
        }
        false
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
            g.exit_code = code;
            g.pid = None;
            g.logs.push_back(format!("[芙芙控台] 教本已結束 (exit={:?})", code));
        });

        Ok(format!("#{:03} 已啟動「{}」", idx, def.name))
    }

    pub async fn summaries(&self) -> Vec<RunningScriptSummary> {
        let map = self.tasks.lock().await;
        let mut out = Vec::new();
        for (&idx, rec) in map.iter() {
            let g = rec.lock().await;
            out.push(RunningScriptSummary {
                idx,
                script_name: g.script_name.clone(),
                running: g.running,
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
