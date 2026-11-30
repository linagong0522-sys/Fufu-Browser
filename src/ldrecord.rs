use crate::cdp::CdpPool;
use crate::recorder::{RecordedStep, Recorder};
use crate::winapi;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration, Instant};

pub fn fufu_records_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("records");
        }
    }
    PathBuf::from("records")
}

pub fn ld_records_dir() -> Option<PathBuf> {
    std::env::var("FUFU_LD_RECORDS_DIR")
        .ok()
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.exists())
}

#[derive(Debug, Clone, Serialize)]
pub struct LdRecordInfo {
    pub file_name: String,
    pub display_name: String,
    /// `"fufu"`（芙芙錄製/合併）或 `"ld"`（雷電原生）
    pub source: String,
    pub size_kb: u64,
    pub duration_ms: u64,
    pub actions_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MergeItem {
    pub file_name: String,
    #[serde(default = "default_one")]
    pub loops: u16,
    #[serde(default)]
    pub pause_after_ms: u64,
}

fn default_one() -> u16 {
    1
}

#[derive(Debug, Clone)]
pub struct PlayOptions {
    pub file_name: String,
    /// `"count"` | `"infinite"` | `"duration"`
    pub loop_mode: String,
    pub loops: u16,
    /// `duration` 模式下的執行分鐘數（1..=1440）
    pub duration_min: u32,
    /// 每輪循環之間的間隔停頓毫秒數（0..=3_600_000）
    pub loop_interval_ms: u64,
    pub speed: f64,
    pub swipe_scale: f64,
    pub top_bar_pct: f64,
    pub offset_x_pct: f64,
    pub offset_y_pct: f64,
    pub aspect_fit: bool,
    pub show_dot: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveRecordState {
    pub recording: bool,
    pub actions_count: usize,
    pub elapsed_ms: u64,
}

struct LiveRecSession {
    started_at_ms: u64,
    actions_count: usize,
    operations: Vec<Value>,
}

struct PlayingEntry {
    label: String,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
struct ParsedAction {
    timing_ms: u64,
    end_dt_ms: u64,
    is_swipe: bool,
    fx1: f64,
    fy1: f64,
    fx2: f64,
    fy2: f64,
    /// 完整原始觸控軌跡點 `(相對於 touchStart 的真實毫秒數, fx, fy)`，還原加速、折返與放手煞車
    points: Vec<(u64, f64, f64)>,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 播放時間軸會扣掉「暫停中的時間」，所以暫停多久都不會讓復播後暴衝跳步。
fn virtual_elapsed(play_start: Instant, pause_accum: Duration, paused_since: Option<Instant>) -> Duration {
    let mut elapsed = play_start.elapsed().saturating_sub(pause_accum);
    if let Some(since) = paused_since {
        elapsed = elapsed.saturating_sub(since.elapsed());
    }
    elapsed
}

/// 暫停期間每 50ms 檢查一次取消／續跑；回傳 false 代表被停止。
async fn wait_while_paused(
    cancel: &AtomicBool,
    pause: &AtomicBool,
    pause_accum: &mut Duration,
    paused_since: &mut Option<Instant>,
) -> bool {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return false;
        }
        if !pause.load(Ordering::SeqCst) {
            if let Some(since) = paused_since.take() {
                *pause_accum = pause_accum.saturating_add(since.elapsed());
            }
            return true;
        }
        if paused_since.is_none() {
            *paused_since = Some(Instant::now());
        }
        sleep(Duration::from_millis(50)).await;
    }
}

pub struct LdRecordPlayer {
    running: Arc<Mutex<HashMap<u16, PlayingEntry>>>,
    live_rec: Arc<Mutex<HashMap<u16, LiveRecSession>>>,
}

impl LdRecordPlayer {
    pub fn new() -> Self {
        let _ = fs::create_dir_all(fufu_records_dir());
        Self {
            running: Arc::new(Mutex::new(HashMap::new())),
            live_rec: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn collect_dir(dir: &Path, source: &str, seen: &mut HashMap<String, LdRecordInfo>) {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("record") {
                continue;
            }
            let file_name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if file_name.is_empty() || seen.contains_key(&file_name) {
                continue;
            }
            let display_name = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&file_name)
                .to_string();
            let size_kb = entry.metadata().map(|m| m.len() / 1024).unwrap_or(0);
            let mut duration_ms = 0u64;
            let mut actions_count = 0usize;
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    duration_ms = v
                        .pointer("/recordInfo/circleDuration")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    if let Some(arr) = v.get("operations").and_then(|x| x.as_array()) {
                        actions_count = arr.len();
                        if duration_ms == 0 {
                            duration_ms = arr
                                .last()
                                .and_then(|o| o.get("timing"))
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0);
                        }
                    }
                }
            }
            seen.insert(
                file_name.clone(),
                LdRecordInfo {
                    file_name,
                    display_name,
                    source: source.to_string(),
                    size_kb,
                    duration_ms,
                    actions_count,
                },
            );
        }
    }

    /// 同時列出「芙芙專屬錄製目錄」與（選用）外部操作錄製目錄全部 `.record` 腳本
    pub fn list_records() -> Vec<LdRecordInfo> {
        let fdir = fufu_records_dir();
        let _ = fs::create_dir_all(&fdir);
        let mut seen: HashMap<String, LdRecordInfo> = HashMap::new();
        Self::collect_dir(&fdir, "fufu", &mut seen);
        if let Some(ld_dir) = ld_records_dir() {
            Self::collect_dir(&ld_dir, "ld", &mut seen);
        }
        let mut out: Vec<LdRecordInfo> = seen.into_values().collect();
        out.sort_by(|a, b| {
            // 芙芙自錄／合併腳本排在最前，同來源依名稱排序
            b.source
                .cmp(&a.source)
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
        out
    }

    /// 清理並驗證純檔名（一律正規化為小寫 `.record`），嚴格阻擋路徑穿越、非法字元與 Windows 保留裝置名
    pub fn sanitize_record_filename(raw_name: &str) -> Result<String, String> {
        let s = raw_name.trim().to_string();
        if s.is_empty() {
            return Err("檔名不可為空".to_string());
        }
        let stem = if s.to_ascii_lowercase().ends_with(".record") {
            s[..s.len() - 7].trim().to_string()
        } else {
            s
        };
        if stem.is_empty() {
            return Err("檔名不可為空".to_string());
        }
        let upper = stem.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
                | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
                | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
        ) {
            return Err("不可使用系統保留裝置名稱".to_string());
        }
        let normalized = format!("{}.record", stem);
        if normalized.contains("..")
            || normalized.contains('/')
            || normalized.contains('\\')
            || normalized
                .chars()
                .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control())
        {
            return Err("檔名包含非法字元".to_string());
        }
        let p = Path::new(&normalized);
        if p.is_absolute() || p.file_name() != Some(OsStr::new(&normalized)) {
            return Err("非法的 .record 檔名（已阻擋路徑穿越）".to_string());
        }
        Ok(normalized)
    }

    /// 嚴格檢驗檔名防止路徑穿越（禁止 `..`、斜線與絕對路徑，並驗證副檔名為 `.record`）；
    /// 優先尋找芙芙專屬目錄 `.\records\`，找不到再回退雷電原生目錄。
    pub fn validate_record_path(file_name: &str) -> Result<PathBuf, String> {
        let p = Path::new(file_name);
        if file_name.is_empty()
            || file_name.contains("..")
            || file_name.contains('/')
            || file_name.contains('\\')
            || p.is_absolute()
            || p.file_name() != Some(OsStr::new(file_name))
            || p.extension().and_then(|e| e.to_str()) != Some("record")
        {
            return Err("非法的 .record 檔名（已阻擋路徑穿越）".to_string());
        }
        let fufu_dir = fufu_records_dir();
        let fufu_full = fufu_dir.join(file_name);
        if fufu_full.exists() {
            if let (Ok(c_base), Ok(c_full)) = (fs::canonicalize(&fufu_dir), fs::canonicalize(&fufu_full)) {
                if !c_full.starts_with(&c_base) {
                    return Err("檔案超出錄製目錄範圍".to_string());
                }
            }
            return Ok(fufu_full);
        }
        if let Some(base) = ld_records_dir() {
            let full = base.join(file_name);
            if let (Ok(c_base), Ok(c_full)) = (fs::canonicalize(&base), fs::canonicalize(&full)) {
                if !c_full.starts_with(&c_base) {
                    return Err("檔案超出外部錄製目錄範圍".to_string());
                }
            }
            return Ok(full);
        }
        Ok(fufu_full)
    }

    /// 將標準 `.record` JSON 寫入 `./records/`（若撞名自動補 `_2` 後綴，絕不靜默覆蓋舊腳本！）
    fn write_fufu_record(file_name: &str, operations: &[Value], circle_duration: u64) -> Result<String, String> {
        let fdir = fufu_records_dir();
        let _ = fs::create_dir_all(&fdir);
        let base_clean = Self::sanitize_record_filename(file_name)?;
        let stem = base_clean.trim_end_matches(".record");
        let mut clean = base_clean.clone();
        let mut k = 2u32;
        while fdir.join(&clean).exists() {
            clean = format!("{}_{}.record", stem, k);
            k += 1;
        }
        let out_path = fdir.join(&clean);
        let doc = json!({
            "operations": operations,
            "recordInfo": {
                "loopType": 0,
                "loopTimes": 1,
                "circleDuration": circle_duration,
                "loopInterval": 0,
                "loopDuration": 0,
                "accelerateTimes": 1,
                "recordName": clean.trim_end_matches(".record"),
                "createTime": now_epoch_ms(),
                "playOnBoot": false,
                "rebootTiming": 0
            }
        });
        let txt = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        winapi::atomic_write(&out_path, txt.as_bytes()).map_err(|e| format!("寫入失敗: {}", e))?;
        Ok(clean)
    }

    /// 改名（保留原所在目錄，並跨目錄檢查同名衝突避免改完被遮蔽！）
    pub fn rename_record(old_name: &str, new_name: &str) -> Result<String, String> {
        let old_path = Self::validate_record_path(old_name)?;
        if !old_path.exists() {
            return Err("找不到原始錄製檔".to_string());
        }
        let new_clean = Self::sanitize_record_filename(new_name)?;
        let parent = old_path.parent().ok_or_else(|| "無效目錄".to_string())?;
        let new_path = parent.join(&new_clean);
        if new_path.exists() && new_path != old_path {
            return Err(format!("檔名「{}」已存在", new_clean));
        }
        let fufu_conflict = fufu_records_dir().join(&new_clean);
        if fufu_conflict.exists() && fufu_conflict != old_path {
            return Err(format!("芙芙錄製夾已有同名檔案「{}」", new_clean));
        }
        if let Some(ld_dir) = ld_records_dir() {
            let ld_conflict = ld_dir.join(&new_clean);
            if ld_conflict.exists() && ld_conflict != old_path {
                return Err(format!("外部錄製夾已有同名檔案「{}」", new_clean));
            }
        }
        fs::rename(&old_path, &new_path).map_err(|e| format!("改名失敗: {}", e))?;
        Ok(new_clean)
    }

    /// 複製副本至 `./records/`（嚴禁自覆寫清成 0 bytes！）
    pub fn duplicate_record(src_name: &str, new_name: Option<&str>) -> Result<String, String> {
        let src_path = Self::validate_record_path(src_name)?;
        if !src_path.exists() {
            return Err("找不到來源錄製檔".to_string());
        }
        let fdir = fufu_records_dir();
        let _ = fs::create_dir_all(&fdir);
        let base_stem = src_name.trim_end_matches(".record");
        let target_clean = match new_name.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(n) => Self::sanitize_record_filename(n)?,
            None => {
                let mut cand = format!("{}_副本.record", base_stem);
                let mut k = 2u32;
                while fdir.join(&cand).exists() {
                    cand = format!("{}_副本{}.record", base_stem, k);
                    k += 1;
                }
                cand
            }
        };
        let dst_path = fdir.join(&target_clean);
        if dst_path == src_path {
            return Err("副本名稱不可與來源檔完全相同".to_string());
        }
        fs::copy(&src_path, &dst_path).map_err(|e| format!("複製失敗: {}", e))?;
        Ok(target_clean)
    }

    /// 刪除指定 `.record` 檔案
    pub fn delete_record(file_name: &str) -> Result<(), String> {
        let p = Self::validate_record_path(file_name)?;
        if !p.exists() {
            return Err("檔案不存在".to_string());
        }
        fs::remove_file(&p).map_err(|e| format!("刪除失敗: {}", e))
    }

    /// 🔗 合併多個 `.record` 腳本為一個全新標準 `.record` 檔案（支援每段重複次數與段間停頓毫秒數！）
    pub fn merge_records(items: &[MergeItem], out_name: &str) -> Result<(String, usize, u64), String> {
        if items.is_empty() {
            return Err("請至少加入 1 個要合併的腳本".to_string());
        }
        let mut loaded: Vec<(Vec<Value>, u64, u16, u64)> = Vec::with_capacity(items.len());
        for it in items {
            let p = Self::validate_record_path(&it.file_name)?;
            let raw = fs::read_to_string(&p)
                .map_err(|e| format!("讀取「{}」失敗: {}", it.file_name, e))?;
            let v: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("解析「{}」失敗: {}", it.file_name, e))?;
            let ops = v
                .get("operations")
                .and_then(|x| x.as_array())
                .cloned()
                .ok_or_else(|| format!("「{}」缺少 operations", it.file_name))?;
            if ops.is_empty() {
                continue;
            }
            let min_t = ops
                .iter()
                .filter_map(|o| o.get("timing").and_then(|x| x.as_u64()))
                .min()
                .unwrap_or(0);
            let max_t = ops
                .iter()
                .filter_map(|o| o.get("timing").and_then(|x| x.as_u64()))
                .max()
                .unwrap_or(min_t);
            let rec_dur = v
                .pointer("/recordInfo/circleDuration")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            // 扣除前導空窗 min_t 避免合併後出現幽靈死等
            let seg_dur = rec_dur
                .saturating_sub(min_t)
                .max(max_t.saturating_sub(min_t) + 120);
            let loops = it.loops.clamp(1, 99);
            let pause = it.pause_after_ms.min(600_000);
            loaded.push((ops, seg_dur, loops, pause));
        }

        let (merged_ops, total_dur) = Self::merge_operation_segments(&loaded);
        if merged_ops.is_empty() {
            return Err("合併結果沒有有效操作步驟".to_string());
        }
        let saved = Self::write_fufu_record(out_name, &merged_ops, total_dur)?;
        Ok((saved, merged_ops.len(), total_dur))
    }

    fn merge_operation_segments(segments: &[(Vec<Value>, u64, u16, u64)]) -> (Vec<Value>, u64) {
        let mut merged = Vec::new();
        let mut cursor_ms: u64 = 0;
        for (ops, seg_dur, loops, pause_after) in segments {
            let base_min = ops
                .iter()
                .filter_map(|o| o.get("timing").and_then(|x| x.as_u64()))
                .min()
                .unwrap_or(0);
            for _ in 0..*loops {
                let mut last_down_pt: Option<(u64, Value)> = None;
                for op in ops {
                    let mut cloned = op.clone();
                    let rel = op
                        .get("timing")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(base_min)
                        .saturating_sub(base_min);
                    let t_abs = cursor_ms + rel;
                    if let Some(obj) = cloned.as_object_mut() {
                        obj.insert("timing".to_string(), json!(t_abs));
                    }
                    if let Some(pt) = op.pointer("/points/0") {
                        match pt.get("state").and_then(|x| x.as_i64()) {
                            Some(1) => last_down_pt = Some((t_abs, pt.clone())),
                            Some(0) => last_down_pt = None,
                            _ => {}
                        }
                    }
                    merged.push(cloned);
                }
                // 若該段尾端漏寫抬手 state:0，自動補發抬手避免與下一段黏成巨幅誤拖曳！
                if let Some((t_abs, mut pt)) = last_down_pt {
                    if let Some(pobj) = pt.as_object_mut() {
                        pobj.insert("state".to_string(), json!(0));
                    }
                    merged.push(json!({
                        "timing": t_abs + 40,
                        "operationId": "PutMultiTouch",
                        "points": [pt]
                    }));
                }
                cursor_ms = cursor_ms.saturating_add((*seg_dur).max(150));
            }
            cursor_ms = cursor_ms.saturating_add(*pause_after);
        }
        (merged, cursor_ms)
    }

    // ───────────────────── 🔴 原生 .record 直接錄製（1:1 雷電座標相容） ─────────────────────

    pub async fn live_rec_start(&self, idx: u16) {
        let mut map = self.live_rec.lock().await;
        map.insert(
            idx,
            LiveRecSession {
                started_at_ms: now_epoch_ms(),
                actions_count: 0,
                operations: Vec::new(),
            },
        );
    }

    pub async fn live_rec_state(&self, idx: u16) -> LiveRecordState {
        let map = self.live_rec.lock().await;
        if let Some(s) = map.get(&idx) {
            LiveRecordState {
                recording: true,
                actions_count: s.actions_count,
                elapsed_ms: now_epoch_ms().saturating_sub(s.started_at_ms),
            }
        } else {
            LiveRecordState {
                recording: false,
                actions_count: 0,
                elapsed_ms: 0,
            }
        }
    }

    pub async fn is_live_recording(&self, idx: u16) -> bool {
        self.live_rec.lock().await.contains_key(&idx)
    }

    /// 供 `cdp_worker` 在錄製期間寫入一筆點擊（座標為純遊戲 iframe 比例 0..1，自動轉為標準雷電 19200×10800）
    pub async fn push_live_tap(&self, idx: u16, fx: f64, fy: f64, hold_ms: u64) {
        let mut map = self.live_rec.lock().await;
        let sess = match map.get_mut(&idx) {
            Some(s) => s,
            None => return,
        };
        let now = now_epoch_ms();
        let hold = hold_ms.clamp(35, 4000);
        let t_end = now.saturating_sub(sess.started_at_ms);
        let t_start = t_end.saturating_sub(hold);
        let (rx, ry) = Self::game_ratio_to_ld_xy(fx, fy);
        sess.operations.push(json!({
            "timing": t_start,
            "operationId": "PutMultiTouch",
            "points": [{"id": 1, "x": rx, "y": ry, "state": 1}]
        }));
        sess.operations.push(json!({
            "timing": t_end.max(t_start + 35),
            "operationId": "PutMultiTouch",
            "points": [{"id": 1, "x": rx, "y": ry, "state": 0}]
        }));
        sess.actions_count += 1;
    }

    /// 供 `cdp_worker` 在錄製期間寫入一筆滑動（若前端帶完整軌跡點 `path` 則原樣保留加速/轉彎/煞車！）
    pub async fn push_live_swipe(
        &self,
        idx: u16,
        fx1: f64,
        fy1: f64,
        fx2: f64,
        fy2: f64,
        dur_ms: u64,
        path: &[(u64, f64, f64)],
    ) {
        let mut map = self.live_rec.lock().await;
        let sess = match map.get_mut(&idx) {
            Some(s) => s,
            None => return,
        };
        let now = now_epoch_ms();
        let dur = dur_ms.clamp(80, 15_000);
        let t_end = now.saturating_sub(sess.started_at_ms);
        let t_start = t_end.saturating_sub(dur);

        if path.len() >= 2 {
            for &(dt, px, py) in path {
                let (rx, ry) = Self::game_ratio_to_ld_xy(px, py);
                sess.operations.push(json!({
                    "timing": t_start + dt.min(dur),
                    "operationId": "PutMultiTouch",
                    "points": [{"id": 1, "x": rx, "y": ry, "state": 1}]
                }));
            }
            let &(_, lx, ly) = path.last().unwrap();
            let (rx, ry) = Self::game_ratio_to_ld_xy(lx, ly);
            sess.operations.push(json!({
                "timing": t_end.max(t_start + 80),
                "operationId": "PutMultiTouch",
                "points": [{"id": 1, "x": rx, "y": ry, "state": 0}]
            }));
        } else {
            let steps = 10usize;
            for step in 0..=steps {
                let r = step as f64 / steps as f64;
                let (rx, ry) = Self::game_ratio_to_ld_xy(fx1 + (fx2 - fx1) * r, fy1 + (fy2 - fy1) * r);
                let t = t_start + ((dur as f64) * r).round() as u64;
                sess.operations.push(json!({
                    "timing": t,
                    "operationId": "PutMultiTouch",
                    "points": [{"id": 1, "x": rx, "y": ry, "state": 1}]
                }));
            }
            let (rx, ry) = Self::game_ratio_to_ld_xy(fx2, fy2);
            sess.operations.push(json!({
                "timing": t_end.max(t_start + 80),
                "operationId": "PutMultiTouch",
                "points": [{"id": 1, "x": rx, "y": ry, "state": 0}]
            }));
        }
        sess.actions_count += 1;
    }

    /// 停止錄製並存檔成標準 `.record`（若未指定檔名自動以時間命名；若無操作則不寫空檔）
    pub async fn live_rec_stop_and_save(
        &self,
        idx: u16,
        name: Option<&str>,
    ) -> Result<Option<(String, usize, u64)>, String> {
        let sess = {
            let mut map = self.live_rec.lock().await;
            map.remove(&idx)
        };
        let sess = match sess {
            Some(s) => s,
            None => return Ok(None),
        };
        if sess.operations.is_empty() {
            return Ok(None);
        }
        let dur = now_epoch_ms().saturating_sub(sess.started_at_ms).max(300);
        let default_name = format!("操作錄製_{}_{}", idx, now_epoch_ms() % 100000);
        let raw_name = name.map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or(&default_name);
        let saved = Self::write_fufu_record(raw_name, &sess.operations, dur)?;
        Ok(Some((saved, sess.actions_count, dur)))
    }

    /// 純遊戲區比例 `(fx, fy)` → 標準雷電直屏座標系（`X∈[0,19200]`, 遊戲區位於 `Y∈[12.5%, 100%]`）
    fn game_ratio_to_ld_xy(fx: f64, fy: f64) -> (i64, i64) {
        let rx = (fx.clamp(-4.0, 5.0) * 19200.0).round() as i64;
        let raw_fy = 0.125 + fy.clamp(-4.0, 5.0) * 0.875;
        let ry = (raw_fy * 10800.0).round() as i64;
        (rx, ry)
    }

    /// 解析 operations JSON 陣列為完整觸控手勢序列（供實際播放與單元測試共用）
    fn parse_operations(
        ops: &[Value],
        top_bar_pct: f64,
        offset_x_pct: f64,
        offset_y_pct: f64,
    ) -> Result<Vec<ParsedAction>, String> {
        let base_w = 19200.0f64;
        let base_h = 10800.0f64;
        let top_bar = top_bar_pct.clamp(0.0, 0.30);
        let valid_h = (1.0 - top_bar).max(0.5);

        // 注意：起點會在下方夾進 [0,1]，但滑動過程中滑鼠常拖出視窗外（實測達 -182% ~ +228%），
        // 絕對不可對 touchMove 夾死在 [0,1]，否則滑到邊框會撞牆截斷變短！
        let to_game_ratio = |x: f64, y: f64| -> (f64, f64) {
            let fx = (x / base_w + offset_x_pct).clamp(-4.0, 5.0);
            let raw_fy = (y / base_h).clamp(-4.0, 5.0);
            let fy = ((raw_fy - top_bar) / valid_h + offset_y_pct).clamp(-4.0, 5.0);
            (fx, fy)
        };

        let mut actions = Vec::new();
        let mut start_timing: Option<u64> = None;
        let mut raw_pts: Vec<(u64, f64, f64)> = Vec::new();

        for op in ops {
            if op.get("operationId").and_then(|x| x.as_str()) != Some("PutMultiTouch") {
                continue;
            }
            let timing = op.get("timing").and_then(|x| x.as_u64()).unwrap_or(0);
            let pts = match op.get("points").and_then(|x| x.as_array()) {
                Some(a) if !a.is_empty() => a,
                _ => continue,
            };
            let pt = &pts[0];
            let state = pt.get("state").and_then(|x| x.as_i64()).unwrap_or(-1);
            let x = pt.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0);
            let y = pt.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0);
            let (fx, fy) = to_game_ratio(x, y);

            if state == 1 {
                if start_timing.is_none() {
                    if x < -1500.0 || x > 21000.0 || y < -1500.0 || y > 13000.0 {
                        continue;
                    }
                    start_timing = Some(timing);
                    raw_pts.clear();
                    // 僅起點夾進視窗內 [0,1] 確保命中遊戲 iframe，後續移動點保留完整視窗外超界座標
                    raw_pts.push((0, fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0)));
                } else if let Some(t0) = start_timing {
                    let dt = timing.saturating_sub(t0);
                    raw_pts.push((dt, fx, fy));
                }
            } else if state == 0 {
                if let Some(t0) = start_timing.take() {
                    if raw_pts.is_empty() {
                        continue;
                    }
                    let end_dt_ms = timing.saturating_sub(t0).clamp(25, 30_000);
                    let (_, sx, sy) = raw_pts[0];
                    let (_, ex, ey) = *raw_pts.last().unwrap();

                    // 累計總路徑長度（捕捉折返/轉彎拖動）並去重過密點（保留轉折、減速段與終點）
                    let mut total_path = 0.0f64;
                    let mut sampled: Vec<(u64, f64, f64)> = Vec::with_capacity(raw_pts.len().min(128));
                    sampled.push(raw_pts[0]);
                    let mut prev_raw = raw_pts[0];
                    let mut last_kept = raw_pts[0];
                    for &p in raw_pts.iter().skip(1) {
                        total_path += ((p.1 - prev_raw.1).powi(2) + (p.2 - prev_raw.2).powi(2)).sqrt();
                        prev_raw = p;
                        let step_dist = ((p.1 - last_kept.1).powi(2) + (p.2 - last_kept.2).powi(2)).sqrt();
                        let step_dt = p.0.saturating_sub(last_kept.0);
                        if (step_dist >= 0.002 && step_dt >= 12) || step_dist >= 0.015 {
                            sampled.push(p);
                            last_kept = p;
                        }
                    }
                    let last_raw = *raw_pts.last().unwrap();
                    if sampled.last() != Some(&last_raw) {
                        sampled.push(last_raw);
                    }

                    let straight_dist = ((ex - sx).powi(2) + (ey - sy).powi(2)).sqrt();
                    let is_swipe = straight_dist > 0.03 || total_path > 0.04;
                    actions.push(ParsedAction {
                        timing_ms: t0,
                        end_dt_ms,
                        is_swipe,
                        fx1: sx,
                        fy1: sy,
                        fx2: ex,
                        fy2: ey,
                        points: sampled,
                    });
                    raw_pts.clear();
                }
            }
        }
        if actions.is_empty() {
            return Err("此 .record 檔未解析出有效觸控動作".to_string());
        }
        Ok(actions)
    }

    fn parse_record(
        file_name: &str,
        top_bar_pct: f64,
        offset_x_pct: f64,
        offset_y_pct: f64,
    ) -> Result<Vec<ParsedAction>, String> {
        let p = Self::validate_record_path(file_name)?;
        let raw = fs::read_to_string(&p).map_err(|e| format!("讀取失敗: {}", e))?;
        let v: Value = serde_json::from_str(&raw).map_err(|e| format!("JSON 解析失敗: {}", e))?;
        let ops = v
            .get("operations")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "無 operations 欄位".to_string())?;
        Self::parse_operations(ops, top_bar_pct, offset_x_pct, offset_y_pct)
    }

    pub async fn stop(&self, idx: u16) -> bool {
        let mut map = self.running.lock().await;
        if let Some(ent) = map.remove(&idx) {
            ent.cancel.store(true, Ordering::SeqCst);
            ent.paused.store(false, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// ⏸ 暫停 .record 播放：目前這一下觸控做完後停在原步驟，時間軸一併凍結。
    pub async fn pause(&self, idx: u16) -> bool {
        let map = self.running.lock().await;
        if let Some(ent) = map.get(&idx) {
            ent.paused.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// ▶ 從暫停的步驟與凍結的時間軸繼續播放。
    pub async fn resume(&self, idx: u16) -> bool {
        let map = self.running.lock().await;
        if let Some(ent) = map.get(&idx) {
            if ent.paused.load(Ordering::SeqCst) {
                ent.paused.store(false, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    pub async fn is_paused(&self, idx: u16) -> bool {
        let map = self.running.lock().await;
        map.get(&idx)
            .map(|e| e.paused.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    pub async fn is_playing(&self, idx: u16) -> bool {
        self.running.lock().await.contains_key(&idx)
    }

    pub async fn paused_map(&self) -> HashMap<u16, bool> {
        let map = self.running.lock().await;
        map.iter()
            .map(|(&k, e)| (k, e.paused.load(Ordering::SeqCst)))
            .collect()
    }

    /// 🛑 全域緊急停止全部正在播放的 `.record`（含無限循環），回傳被停止的台號清單
    pub async fn stop_all(&self) -> Vec<u16> {
        let mut map = self.running.lock().await;
        let mut ids = Vec::with_capacity(map.len());
        for (idx, ent) in map.drain() {
            ent.cancel.store(true, Ordering::SeqCst);
            ids.push(idx);
        }
        ids
    }

    /// 🛑 全域緊急停止全部正在錄製中的原生 `.record`
    pub async fn live_rec_stop_all(&self) -> usize {
        let mut map = self.live_rec.lock().await;
        let n = map.len();
        map.clear();
        n
    }

    pub async fn live_recording_ids(&self) -> Vec<u16> {
        let map = self.live_rec.lock().await;
        let mut ids: Vec<u16> = map.keys().copied().collect();
        ids.sort();
        ids
    }

    pub async fn status_map(&self) -> HashMap<u16, String> {
        let map = self.running.lock().await;
        map.iter().map(|(&k, e)| (k, e.label.clone())).collect()
    }

    /// 播放 `.record`（完整支援雷電三大模式：指定次數 / ♾️ 手動停止前無限循環 / ⏱️ 定時 N 分鐘循環 ＋ 每輪間隔秒數！）
    pub async fn play(
        &self,
        cdp: Arc<CdpPool>,
        recorder_opt: Option<Arc<Recorder>>,
        idx: u16,
        opts: PlayOptions,
    ) -> Result<usize, String> {
        let actions = Self::parse_record(
            &opts.file_name,
            opts.top_bar_pct,
            opts.offset_x_pct,
            opts.offset_y_pct,
        )?;
        let count = actions.len();

        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        let clean_title = opts.file_name.trim_end_matches(".record").to_string();
        let speed = opts.speed.clamp(0.5, 8.0);
        let loop_interval_ms = opts.loop_interval_ms.min(3_600_000);
        let mode = if recorder_opt.is_some() {
            "count".to_string()
        } else {
            match opts.loop_mode.as_str() {
                "infinite" | "duration" => opts.loop_mode.clone(),
                _ => "count".to_string(),
            }
        };
        let target_loops: u32 = if recorder_opt.is_some() {
            1
        } else {
            (opts.loops as u32).clamp(1, 9999)
        };
        let duration_limit = Duration::from_secs((opts.duration_min.clamp(1, 1440) as u64) * 60);

        // 原子替換舊播放任務（在同一把鎖內設 old.cancel=true，徹底杜絕雙擊播放產生關不掉的殭屍無限循環！）
        {
            let mut map = self.running.lock().await;
            let tag = if recorder_opt.is_some() {
                format!("🎯轉譯中: {}", clean_title)
            } else if mode == "infinite" {
                format!("{} (♾️ 第1輪)", clean_title)
            } else if mode == "duration" {
                format!("{} (⏱️{}分 第1輪)", clean_title, opts.duration_min.clamp(1, 1440))
            } else {
                format!("{} (1/{})", clean_title, target_loops)
            };
            if let Some(old) = map.insert(
                idx,
                PlayingEntry {
                    label: tag,
                    cancel: cancel.clone(),
                    paused: pause.clone(),
                },
            ) {
                old.cancel.store(true, Ordering::SeqCst);
            }
        }

        let running_map = self.running.clone();
        let top_bar_pct = opts.top_bar_pct;
        let swipe_scale = opts.swipe_scale;
        let aspect_fit = opts.aspect_fit;
        let show_dot = opts.show_dot;

        tokio::spawn(async move {
            let port = 19200 + idx;
            let mut transcribed: Vec<RecordedStep> = Vec::new();
            let mut prev_t: u64 = 0;
            let play_start = Instant::now();
            let mut round: u32 = 0;
            let mut pause_accum = Duration::ZERO;
            let mut paused_since: Option<Instant> = None;

            'outer: loop {
                if !wait_while_paused(&cancel, &pause, &mut pause_accum, &mut paused_since).await {
                    break 'outer;
                }
                if cancel.load(Ordering::SeqCst) {
                    break 'outer;
                }
                if mode == "count" && round >= target_loops {
                    break 'outer;
                }
                if mode == "duration"
                    && round > 0
                    && virtual_elapsed(play_start, pause_accum, paused_since) >= duration_limit
                {
                    break 'outer;
                }
                round += 1;

                // 即時更新輪數顯示
                {
                    let mut map = running_map.lock().await;
                    if let Some(ent) = map.get_mut(&idx) {
                        if Arc::ptr_eq(&ent.cancel, &cancel) && recorder_opt.is_none() {
                            ent.label = match mode.as_str() {
                                "infinite" => format!("{} (♾️ 第{}輪)", clean_title, round),
                                "duration" => {
                                    let rem_sec = duration_limit
                                        .saturating_sub(virtual_elapsed(play_start, pause_accum, paused_since))
                                        .as_secs();
                                    format!(
                                        "{} (⏱️剩{}:{:02} 第{}輪)",
                                        clean_title,
                                        rem_sec / 60,
                                        rem_sec % 60,
                                        round
                                    )
                                }
                                _ => format!("{} ({}/{})", clean_title, round, target_loops),
                            };
                        }
                    }
                }

                // 使用「扣除暫停時間」的虛擬時間軸對齊 timing_ms / speed，暫停再久也不會暴衝跳步！
                let loop_start_v = virtual_elapsed(play_start, pause_accum, paused_since);
                let first_t = actions.first().map(|a| a.timing_ms).unwrap_or(0);
                for (i, act) in actions.iter().enumerate() {
                    if !wait_while_paused(&cancel, &pause, &mut pause_accum, &mut paused_since).await {
                        break 'outer;
                    }
                    if cancel.load(Ordering::SeqCst) {
                        break 'outer;
                    }
                    if mode == "duration"
                        && virtual_elapsed(play_start, pause_accum, paused_since) >= duration_limit
                    {
                        break 'outer;
                    }
                    let target_ms = (((act.timing_ms.saturating_sub(first_t)) as f64) / speed).round() as u64;
                    loop {
                        if !wait_while_paused(&cancel, &pause, &mut pause_accum, &mut paused_since).await {
                            break 'outer;
                        }
                        if cancel.load(Ordering::SeqCst) {
                            break 'outer;
                        }
                        if mode == "duration"
                            && virtual_elapsed(play_start, pause_accum, paused_since) >= duration_limit
                        {
                            break 'outer;
                        }
                        let elapsed = virtual_elapsed(play_start, pause_accum, paused_since)
                            .saturating_sub(loop_start_v)
                            .as_millis() as u64;
                        if elapsed >= target_ms {
                            break;
                        }
                        let rem = (target_ms - elapsed).min(100);
                        sleep(Duration::from_millis(rem)).await;
                    }
                    if cancel.load(Ordering::SeqCst) {
                        break 'outer;
                    }

                    // 🎯 若啟用「一鍵語意轉譯模式」，在每次點擊前旁路呼叫 FairyGUI 語意探針抓出真實節點名/文字！
                    if recorder_opt.is_some() {
                        let dt = if i == 0 {
                            0
                        } else {
                            act.timing_ms.saturating_sub(prev_t).clamp(150, 15000)
                        };
                        prev_t = act.timing_ms;
                        let g_fy1 = if top_bar_pct == 0.0 {
                            ((act.fy1 - 0.125) / 0.875).clamp(0.0, 1.0)
                        } else {
                            act.fy1
                        };
                        let g_fy2 = if top_bar_pct == 0.0 {
                            ((act.fy2 - 0.125) / 0.875).clamp(0.0, 1.0)
                        } else {
                            act.fy2
                        };
                        if act.is_swipe {
                            transcribed.push(RecordedStep {
                                kind: "swipe".to_string(),
                                dt_ms: dt,
                                fx: act.fx1,
                                fy: g_fy1,
                                fx1: act.fx1,
                                fy1: g_fy1,
                                fx2: act.fx2,
                                fy2: g_fy2,
                                node_name: String::new(),
                                node_text: String::new(),
                                node_path: String::new(),
                                top_popup: String::new(),
                            });
                        } else {
                            let hit = cdp.hit_test_fgui(port, act.fx1, g_fy1).await;
                            transcribed.push(RecordedStep {
                                kind: "tap".to_string(),
                                dt_ms: dt,
                                fx: (act.fx1 * 10000.0).round() / 10000.0,
                                fy: (g_fy1 * 10000.0).round() / 10000.0,
                                fx1: 0.0,
                                fy1: 0.0,
                                fx2: 0.0,
                                fy2: 0.0,
                                node_name: hit.get("node_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                node_text: hit.get("node_text").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                node_path: hit.get("node_path").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                top_popup: hit.get("top_popup").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            });
                        }
                    }

                    if act.is_swipe && act.points.len() >= 2 {
                        let _ = cdp
                            .play_ld_gesture(
                                port,
                                &act.points,
                                act.end_dt_ms,
                                speed,
                                swipe_scale,
                                aspect_fit,
                                show_dot,
                                &cancel,
                            )
                            .await;
                    } else {
                        let hold = ((act.end_dt_ms as f64) / speed).round() as u64;
                        let _ = cdp
                            .tap_ld_ex(port, act.fx1, act.fy1, hold, aspect_fit, show_dot)
                            .await;
                    }
                }

                // 若還有下一輪，執行每輪間隔停頓（暫停時一起凍結，支援隨時秒停）
                let has_next = match mode.as_str() {
                    "infinite" => true,
                    "duration" => {
                        virtual_elapsed(play_start, pause_accum, paused_since) < duration_limit
                    }
                    _ => round < target_loops,
                };
                if has_next {
                    let wait_ms = loop_interval_ms.max(300);
                    let wait_v0 = virtual_elapsed(play_start, pause_accum, paused_since);
                    while virtual_elapsed(play_start, pause_accum, paused_since)
                        .saturating_sub(wait_v0)
                        .as_millis()
                        < wait_ms as u128
                    {
                        if !wait_while_paused(&cancel, &pause, &mut pause_accum, &mut paused_since).await {
                            break 'outer;
                        }
                        if cancel.load(Ordering::SeqCst) {
                            break 'outer;
                        }
                        if mode == "duration"
                            && virtual_elapsed(play_start, pause_accum, paused_since) >= duration_limit
                        {
                            break 'outer;
                        }
                        let rem = (wait_ms as u128).saturating_sub(
                            virtual_elapsed(play_start, pause_accum, paused_since)
                                .saturating_sub(wait_v0)
                                .as_millis(),
                        );
                        sleep(Duration::from_millis(rem.min(120) as u64)).await;
                    }
                }
            }
            if cancel.load(Ordering::SeqCst) {
                // 若為中途被急停，立即強制解鎖可能卡住的 touchStart，確保玩家隨時可點可滑！
                cdp.release_stuck_touch(port).await;
            }
            if let Some(rec) = recorder_opt {
                if !transcribed.is_empty() {
                    let _ = rec.import_steps(idx, transcribed).await;
                }
            }
            cancel.store(true, Ordering::SeqCst);
            let mut map = running_map.lock().await;
            if let Some(ent) = map.get(&idx) {
                if Arc::ptr_eq(&ent.cancel, &cancel) {
                    map.remove(&idx);
                }
            }
        });

        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_gesture_preserves_out_of_bounds_drag() {
        let ops = vec![
            json!({"operationId":"PutMultiTouch","timing":100,"points":[{"state":1,"x":9600,"y":5400}]}),
            json!({"operationId":"PutMultiTouch","timing":250,"points":[{"state":1,"x":-32020,"y":23660}]}),
            json!({"operationId":"PutMultiTouch","timing":300,"points":[{"state":0,"x":-32020,"y":23660}]}),
        ];
        let acts = LdRecordPlayer::parse_operations(&ops, 0.0, 0.0, 0.0).unwrap();
        assert_eq!(acts.len(), 1);
        assert!(acts[0].is_swipe);
        let (_, end_fx, end_fy) = *acts[0].points.last().unwrap();
        assert!(end_fx < -1.5, "應完整保留拖出視窗外的負 X 座標，實際={}", end_fx);
        assert!(end_fy > 2.0, "應完整保留拖出視窗外的超界 Y 座標，實際={}", end_fy);
    }

    #[test]
    fn test_parse_gesture_preserves_trajectory_and_brake() {
        let ops = vec![
            json!({"operationId":"PutMultiTouch","timing":1000,"points":[{"state":1,"x":9600,"y":8640}]}),
            json!({"operationId":"PutMultiTouch","timing":1200,"points":[{"state":1,"x":9600,"y":6480}]}),
            json!({"operationId":"PutMultiTouch","timing":3400,"points":[{"state":1,"x":9600,"y":3240}]}),
            json!({"operationId":"PutMultiTouch","timing":3700,"points":[{"state":0,"x":9600,"y":3240}]}),
        ];
        let acts = LdRecordPlayer::parse_operations(&ops, 0.0, 0.0, 0.0).unwrap();
        assert_eq!(acts.len(), 1);
        assert!(acts[0].is_swipe);
        assert_eq!(acts[0].end_dt_ms, 2700);
        assert_eq!(acts[0].points.len(), 3);
        assert_eq!(acts[0].points.last().unwrap().0, 2400);
    }

    #[test]
    fn test_validate_record_path_blocks_traversal() {
        assert!(LdRecordPlayer::validate_record_path("../secret.record").is_err());
        assert!(LdRecordPlayer::validate_record_path(r"C:\Windows\win.ini").is_err());
        assert!(LdRecordPlayer::validate_record_path("sub/a.record").is_err());
        assert!(LdRecordPlayer::validate_record_path("foo.txt").is_err());
        assert!(LdRecordPlayer::validate_record_path("恭喜發財.record").is_ok());
    }

    #[test]
    fn test_merge_operation_segments_timing() {
        let seg1 = vec![
            json!({"operationId":"PutMultiTouch","timing":100,"points":[{"state":1,"x":5000,"y":5000}]}),
            json!({"operationId":"PutMultiTouch","timing":300,"points":[{"state":0,"x":5000,"y":5000}]}),
        ];
        let seg2 = vec![
            json!({"operationId":"PutMultiTouch","timing":50,"points":[{"state":1,"x":8000,"y":8000}]}),
            json!({"operationId":"PutMultiTouch","timing":250,"points":[{"state":0,"x":8000,"y":8000}]}),
        ];
        // seg1 跑 2 輪（每輪 500ms）＋ 停 1000ms → seg2 應從 2000ms 開始！
        let (merged, total) = LdRecordPlayer::merge_operation_segments(&[
            (seg1, 500, 2, 1000),
            (seg2, 400, 1, 0),
        ]);
        assert_eq!(merged.len(), 6);
        assert_eq!(merged[0]["timing"].as_u64(), Some(0));
        assert_eq!(merged[2]["timing"].as_u64(), Some(500));
        assert_eq!(merged[4]["timing"].as_u64(), Some(2000));
        assert_eq!(total, 2400);
    }

    #[test]
    fn test_game_ratio_roundtrip_with_ld_coords() {
        let (rx, ry) = LdRecordPlayer::game_ratio_to_ld_xy(0.5, 0.5);
        assert_eq!(rx, 9600);
        // 0.125 + 0.5 * 0.875 = 0.5625 -> 6075
        assert_eq!(ry, 6075);
        // 滿版模式（top_bar_pct=0.125）讀回原比例應完美還原 0.5, 0.5
        let ops = vec![
            json!({"operationId":"PutMultiTouch","timing":10,"points":[{"state":1,"x":rx,"y":ry}]}),
            json!({"operationId":"PutMultiTouch","timing":80,"points":[{"state":0,"x":rx,"y":ry}]}),
        ];
        let acts = LdRecordPlayer::parse_operations(&ops, 0.125, 0.0, 0.0).unwrap();
        assert!((acts[0].fx1 - 0.5).abs() < 0.002);
        assert!((acts[0].fy1 - 0.5).abs() < 0.002);
    }
}
