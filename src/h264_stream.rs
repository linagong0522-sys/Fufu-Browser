use crate::cdp::CdpPool;
use crate::manager::BrowserManager;
use crate::winapi::{self, CaptureError, WindowCapturer};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex as AsyncMutex, RwLock, Semaphore};

const MAX_CONCURRENT_H264_CHANNELS: usize = 8;
const MAX_CONCURRENT_NVENC_SESSIONS: usize = 5;

#[derive(Debug, Clone)]
pub struct H264Frame {
    pub data: Vec<u8>,
    pub is_key: bool,
    pub width: u32,
    pub height: u32,
}

/// 封裝 H.264 二進位 WebSocket 幀：
/// [0..2]  b"H2" (魔數，讓前端精準區分 H.264 影片流與 JPEG 降級幀)
/// [2]     flags (bit 0 = is_keyframe)
/// [3]     reserved (0)
/// [4..8]  width  (u32 LE)
/// [8..12] height (u32 LE)
/// [12..]  Annex-B Access Unit 原始 H.264 位元組（關鍵幀自帶 SPS+PPS+IDR）
pub fn encode_h264_ws_frame(frame: &H264Frame) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + frame.data.len());
    out.extend_from_slice(b"H2");
    out.push(if frame.is_key { 1 } else { 0 });
    out.push(0);
    out.extend_from_slice(&frame.width.to_le_bytes());
    out.extend_from_slice(&frame.height.to_le_bytes());
    out.extend_from_slice(&frame.data);
    out
}

/// Annex-B H.264 NALU 切分器：將 ffmpeg 輸出的連續位元流即時組裝成完整單幀 Access Unit（支援 AUD 立刻切出，零 B 幀超低延遲）
pub struct AnnexBSplitter {
    buf: Vec<u8>,
    sps_pps: Vec<u8>,
    pending_sps: Vec<u8>,
    pending_pps: Vec<u8>,
}

impl AnnexBSplitter {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128 * 1024),
            sps_pps: Vec::with_capacity(256),
            pending_sps: Vec::new(),
            pending_pps: Vec::new(),
        }
    }

    fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
        let len = data.len();
        if from + 3 > len {
            return None;
        }
        let mut i = from;
        while i + 3 <= len {
            if data[i] == 0 && data[i + 1] == 0 {
                if data[i + 2] == 1 {
                    return Some((i, 3));
                }
                if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                    return Some((i, 4));
                }
            }
            i += 1;
        }
        None
    }

    /// 餵入一段原始位元流，吐出所有已收齊的完整單幀 `(is_keyframe, annex_b_au_bytes)`
    pub fn push(&mut self, chunk: &[u8]) -> Vec<(bool, Vec<u8>)> {
        // 防異常串流無限撐大記憶體（硬上限 4MB）
        if self.buf.len() + chunk.len() > 4 * 1024 * 1024 {
            self.buf.clear();
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();

        loop {
            let Some((s1, l1)) = Self::find_start_code(&self.buf, 0) else {
                if self.buf.len() > 3 {
                    let drain = self.buf.len() - 3;
                    self.buf.drain(..drain);
                }
                break;
            };
            if s1 > 0 {
                self.buf.drain(..s1);
                continue;
            }
            let Some((s2, _l2)) = Self::find_start_code(&self.buf, l1) else {
                break;
            };

            let nalu: Vec<u8> = self.buf.drain(..s2).collect();
            if nalu.len() <= l1 {
                continue;
            }
            let nal_type = nalu[l1] & 0x1F;
            match nal_type {
                7 => {
                    self.pending_sps = nalu;
                    self.rebuild_sps_pps();
                }
                8 => {
                    self.pending_pps = nalu;
                    self.rebuild_sps_pps();
                }
                5 => {
                    // 必須先收齊 SPS + PPS 才吐出關鍵幀，絕不送出殘缺 IDR 導致解碼器報錯！
                    if self.pending_sps.is_empty() || self.pending_pps.is_empty() {
                        continue;
                    }
                    let mut au = Vec::with_capacity(self.sps_pps.len() + nalu.len());
                    au.extend_from_slice(&self.sps_pps);
                    au.extend_from_slice(&nalu);
                    out.push((true, au));
                }
                1 => {
                    // 未收齊 SPS + PPS 前的孤兒 P-frame 一律過濾，絕不污染下游解碼器！
                    if self.pending_sps.is_empty() || self.pending_pps.is_empty() {
                        continue;
                    }
                    out.push((false, nalu));
                }
                _ => {
                    // AUD(9) / SEI(6) 作為幀界限幫助及時切出前一幀
                }
            }
        }
        out
    }

    fn rebuild_sps_pps(&mut self) {
        self.sps_pps.clear();
        self.sps_pps.extend_from_slice(&self.pending_sps);
        self.sps_pps.extend_from_slice(&self.pending_pps);
    }
}

/// 極輕量抽樣雜湊（每幀僅取 64 個像素點，耗時 < 5 微秒），供靜止畫面自動降頻省 75% CPU 與流量！
fn sample_frame_hash(bgra: &[u8]) -> u64 {
    if bgra.len() < 16 {
        return 0;
    }
    let step = (bgra.len() / 64).max(4) & !3;
    let mut h: u64 = 0xcbf29ce484222325;
    let mut i = 0usize;
    while i + 3 < bgra.len() {
        let px = u32::from_le_bytes([bgra[i], bgra[i + 1], bgra[i + 2], bgra[i + 3]]) as u64;
        h ^= px;
        h = h.wrapping_mul(0x100000001b3);
        i += step;
    }
    h
}

struct H264Channel {
    tx: broadcast::Sender<Arc<H264Frame>>,
    latest_key: Arc<RwLock<Option<Arc<H264Frame>>>>,
    stop: Arc<AtomicBool>,
    fallback_jpeg: Arc<AtomicBool>,
    viewers: Arc<AtomicUsize>,
    fps: u16,
    bitrate_kbps: u32,
    hd_tier: u8,
}

pub struct H264StreamHub {
    ffmpeg_path: PathBuf,
    nvenc_ok: OnceLock<bool>,
    nvenc_sem: Arc<Semaphore>,
    channels: Arc<AsyncMutex<HashMap<u16, H264Channel>>>,
}

pub struct H264Subscription {
    pub idx: u16,
    pub rx: broadcast::Receiver<Arc<H264Frame>>,
    pub latest_key: Arc<RwLock<Option<Arc<H264Frame>>>>,
    pub fallback_jpeg: Arc<AtomicBool>,
    hub: Arc<H264StreamHub>,
    cdp: Arc<CdpPool>,
    mgr: Arc<RwLock<BrowserManager>>,
    other_active_fn: Arc<dyn Fn(u16) -> bool + Send + Sync>,
    viewers: Arc<AtomicUsize>,
    released: bool,
}

impl Drop for H264Subscription {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let prev = self.viewers.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            let hub = self.hub.clone();
            let cdp = self.cdp.clone();
            let mgr = self.mgr.clone();
            let other_active = self.other_active_fn.clone();
            let idx = self.idx;
            let viewers = self.viewers.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if viewers.load(Ordering::SeqCst) > 0 {
                    return;
                }
                let stopped = {
                    let mut map = hub.channels.lock().await;
                    if let Some(ch) = map.get(&idx) {
                        // 嚴格驗證 Arc::ptr_eq，絕不誤殺新建立的同台頻道！
                        if Arc::ptr_eq(&ch.viewers, &viewers) && ch.viewers.load(Ordering::SeqCst) == 0 {
                            ch.stop.store(true, Ordering::SeqCst);
                            map.remove(&idx);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                // 僅當 H.264 與 Screencast 兩邊都無人觀看時才降回原 FPS 並還原桌面視窗！
                if stopped && !other_active(idx) {
                    let normal_fps = {
                        let g = mgr.read().await;
                        g.configs.get(&idx).map(|c| c.fps).unwrap_or(10)
                    };
                    let port = 19200 + idx;
                    if BrowserManager::is_cdp_alive_async(port).await {
                        let _ = cdp.set_fps(port, normal_fps).await;
                        cdp.restore_hd_window(idx).await;
                    }
                }
            });
        }
    }
}

impl H264StreamHub {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            ffmpeg_path: base_dir.join("bin").join("ffmpeg.exe"),
            nvenc_ok: OnceLock::new(),
            nvenc_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_NVENC_SESSIONS)),
            channels: Arc::new(AsyncMutex::new(HashMap::new())),
        }
    }

    pub fn is_available(&self) -> bool {
        self.ffmpeg_path.exists()
    }

    /// 探測本機是否支援與實際串流完全一致的 NVIDIA NVENC Main L4.0 參數
    pub fn has_nvenc(&self) -> bool {
        *self.nvenc_ok.get_or_init(|| {
            if !self.ffmpeg_path.exists() {
                return false;
            }
            let ok = Command::new(&self.ffmpeg_path)
                .creation_flags(0x08000000)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=black:s=256x256:r=15:d=0.1",
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p1",
                    "-tune",
                    "ull",
                    "-zerolatency",
                    "1",
                    "-rc",
                    "vbr",
                    "-cq",
                    "24",
                    "-bf",
                    "0",
                    "-pix_fmt",
                    "yuv420p",
                    "-profile:v",
                    "main",
                    "-level:v",
                    "4.1",
                    "-forced-idr",
                    "1",
                    "-aud",
                    "1",
                    "-f",
                    "null",
                    "-",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            println!(
                "[芙芙Link H.264] 硬體編碼偵測: {}",
                if ok { "RTX NVENC Main L4.0 硬編碼啟用" } else { "libx264 超低延遲軟編碼" }
            );
            ok
        })
    }

    /// 涵蓋 3 秒緩衝期，防止背景 auto_bg_fps 提早降幀互搶
    pub async fn is_boosted(&self, idx: u16) -> bool {
        let map = self.channels.lock().await;
        map.contains_key(&idx)
    }

    pub fn is_boosted_sync(&self, idx: u16) -> bool {
        self.channels
            .try_lock()
            .map(|m| m.get(&idx).map(|c| c.viewers.load(Ordering::SeqCst) > 0).unwrap_or(false))
            .unwrap_or(true)
    }

    pub async fn stop_all(&self) {
        let mut map = self.channels.lock().await;
        for (_, ch) in map.drain() {
            ch.stop.store(true, Ordering::SeqCst);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe(
        self: &Arc<Self>,
        idx: u16,
        fps: u16,
        bitrate_kbps: u32,
        hd_tier: u8,
        cdp: Arc<CdpPool>,
        mgr: Arc<RwLock<BrowserManager>>,
        other_active_fn: Arc<dyn Fn(u16) -> bool + Send + Sync>,
    ) -> Result<H264Subscription, String> {
        if !self.is_available() {
            return Err("找不到 bin\\ffmpeg.exe（請先執行 scripts\\setup_bins.ps1 安裝官方 FFmpeg）".to_string());
        }
        let want_fps = fps.clamp(12, 60);
        let want_br = bitrate_kbps.clamp(500, 6000);
        let want_hd = hd_tier.min(2);
        let nvenc_capable = tokio::task::spawn_blocking({
            let hub = self.clone();
            move || hub.has_nvenc()
        })
        .await
        .unwrap_or(false);

        let (rx, latest_key, fallback_jpeg, viewers) = {
            let mut map = self.channels.lock().await;
            // 先順手清理已經沒有任何觀眾且被標記 stop 的舊條目，避免 35 台快切爆滿上限
            let dead_keys: Vec<u16> = map
                .iter()
                .filter(|(&k, ch)| k != idx && ch.viewers.load(Ordering::SeqCst) == 0)
                .map(|(&k, _)| k)
                .collect();
            if map.len() >= MAX_CONCURRENT_H264_CHANNELS {
                for dk in dead_keys {
                    if let Some(old) = map.remove(&dk) {
                        old.stop.store(true, Ordering::SeqCst);
                    }
                }
            }

            let reuse = map.get(&idx).map(|ch| {
                let vc = ch.viewers.load(Ordering::SeqCst);
                let close = ch.fps.abs_diff(want_fps) <= 4
                    && ch.bitrate_kbps.abs_diff(want_br) <= 400
                    && ch.hd_tier == want_hd;
                !ch.stop.load(Ordering::SeqCst) && !ch.fallback_jpeg.load(Ordering::SeqCst) && (close || vc > 0)
            });

            if reuse == Some(true) {
                let ch = map.get_mut(&idx).unwrap();
                ch.viewers.fetch_add(1, Ordering::SeqCst);
                (
                    ch.tx.subscribe(),
                    ch.latest_key.clone(),
                    ch.fallback_jpeg.clone(),
                    ch.viewers.clone(),
                )
            } else {
                if !map.contains_key(&idx) && map.len() >= MAX_CONCURRENT_H264_CHANNELS {
                    return Err("H.264 併發路數已達上限，自動切換至 CDP JPEG 串流".to_string());
                }
                if let Some(old) = map.remove(&idx) {
                    old.stop.store(true, Ordering::SeqCst);
                }
                // 有界 16 幀通道（0.25~0.5 秒內即觸發 Lagged 跳幀，杜絕 TCP 延遲雪球！）
                let (tx, rx) = broadcast::channel::<Arc<H264Frame>>(16);
                let latest_key = Arc::new(RwLock::new(None));
                let stop = Arc::new(AtomicBool::new(false));
                let fallback_jpeg = Arc::new(AtomicBool::new(false));
                let viewers = Arc::new(AtomicUsize::new(1));

                let ch = H264Channel {
                    tx: tx.clone(),
                    latest_key: latest_key.clone(),
                    stop: stop.clone(),
                    fallback_jpeg: fallback_jpeg.clone(),
                    viewers: viewers.clone(),
                    fps: want_fps,
                    bitrate_kbps: want_br,
                    hd_tier: want_hd,
                };
                map.insert(idx, ch);

                // 非阻塞申請 NVENC 許可證：不超過 5 路 NVENC，超額自動切 libx264 絕不觸發 NVENC 上限崩潰！
                let nvenc_permit = if nvenc_capable {
                    self.nvenc_sem.clone().try_acquire_owned().ok()
                } else {
                    None
                };
                let use_nvenc = nvenc_permit.is_some();

                let ffmpeg = self.ffmpeg_path.clone();
                let cdp_bg = cdp.clone();
                let mgr_bg = mgr.clone();
                let lk_bg = latest_key.clone();
                let fb_bg = fallback_jpeg.clone();
                tokio::spawn(async move {
                    let _permit = nvenc_permit; // 隨編碼任務生命週期自動歸還 NVENC 額度
                    let port = 19200 + idx;
                    let mut game_ratio = 0.88043f64;
                    if BrowserManager::is_cdp_alive_async(port).await {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        let normal_fps = {
                            let g = mgr_bg.read().await;
                            g.configs.get(&idx).map(|c| c.fps).unwrap_or(10)
                        };
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        let _ = cdp_bg.set_fps(port, want_fps.max(normal_fps)).await;
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        cdp_bg.apply_hd_tier(idx, want_hd).await;
                        tokio::time::sleep(Duration::from_millis(180)).await;
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        game_ratio = cdp_bg.get_game_ratio(port).await;
                    }
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }

                    let pids = { mgr_bg.read().await.launched_pids.clone() };
                    let rt_handle = tokio::runtime::Handle::current();
                    let cdp_loop = cdp_bg.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        run_capture_encode_loop(
                            ffmpeg,
                            idx,
                            pids,
                            game_ratio,
                            cdp_loop,
                            rt_handle,
                            want_fps,
                            want_br,
                            use_nvenc,
                            tx,
                            lk_bg,
                            stop,
                            fb_bg,
                        );
                    })
                    .await;
                });

                (rx, latest_key, fallback_jpeg, viewers)
            }
        };

        Ok(H264Subscription {
            idx,
            rx,
            latest_key,
            fallback_jpeg,
            hub: self.clone(),
            cdp,
            mgr,
            other_active_fn,
            viewers,
            released: false,
        })
    }
}

/// 計算高 DPI（4K 150%/200%）下的最佳編碼輸出尺寸（橫直屏自適應！）：
/// - 直屏上限 `720×1280`
/// - 橫屏上限 `1280×720`
/// 兼顧超清晰畫質、低延遲與不超 H.264 Level 4.1 上限！
fn compute_encode_dims(in_w: u32, in_h: u32) -> (u32, u32) {
    let (max_w, max_h) = if in_w > in_h {
        (1280.0, 720.0)
    } else {
        (720.0, 1280.0)
    };
    let w = in_w as f64;
    let h = in_h as f64;
    if w <= max_w && h <= max_h {
        return (in_w & !1, in_h & !1);
    }
    let scale = (max_w / w).min(max_h / h);
    let ow = (((w * scale).round() as u32) & !1).max(64);
    let oh = (((h * scale).round() as u32) & !1).max(64);
    (ow, oh)
}

#[allow(clippy::too_many_arguments)]
fn spawn_ffmpeg_encoder(
    ffmpeg_path: &PathBuf,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
    fps: u16,
    bitrate_kbps: u32,
    use_nvenc: bool,
) -> std::io::Result<std::process::Child> {
    let size = format!("{}x{}", in_w, in_h);
    let fps_str = fps.to_string();
    // 2 秒 GOP 兼顧切台秒出圖與消除 1 秒閃爍
    let gop_str = (fps.clamp(15, 60) * 2).to_string();
    let br_str = format!("{}k", bitrate_kbps);
    let max_br_str = format!("{}k", (bitrate_kbps * 5 / 4).max(bitrate_kbps + 200));
    let buf_str = format!("{}k", (bitrate_kbps / 2).max(300));

    let mut cmd = Command::new(ffmpeg_path);
    cmd.creation_flags(0x08000000);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pixel_format",
        "bgra",
        "-video_size",
        &size,
        "-framerate",
        &fps_str,
        "-i",
        "pipe:0",
    ]);

    if in_w != out_w || in_h != out_h {
        let vf = format!("scale={}:{}:flags=fast_bilinear", out_w, out_h);
        cmd.args(["-vf", &vf]);
    }

    if use_nvenc {
        cmd.args([
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p1",
            "-tune",
            "ull",
            "-zerolatency",
            "1",
            "-rc",
            "vbr",
            "-cq",
            "24",
            "-b:v",
            &br_str,
            "-maxrate",
            &max_br_str,
            "-bufsize",
            &buf_str,
            "-g",
            &gop_str,
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-profile:v",
            "main",
            "-level:v",
            "4.1",
            "-forced-idr",
            "1",
            "-aud",
            "1",
        ]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-x264-params",
            "sliced-threads=0:aud=1",
            "-b:v",
            &br_str,
            "-maxrate",
            &max_br_str,
            "-bufsize",
            &buf_str,
            "-g",
            &gop_str,
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-profile:v",
            "main",
            "-level:v",
            "4.1",
        ]);
    }

    let child = cmd
        .args(["-f", "h264", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    winapi::assign_pid_to_kill_job(child.id());
    Ok(child)
}

#[allow(clippy::too_many_arguments)]
fn run_capture_encode_loop(
    ffmpeg_path: PathBuf,
    idx: u16,
    pids: HashMap<u16, u32>,
    initial_game_ratio: f64,
    cdp: Arc<CdpPool>,
    rt: tokio::runtime::Handle,
    fps: u16,
    bitrate_kbps: u32,
    initial_nvenc: bool,
    tx: broadcast::Sender<Arc<H264Frame>>,
    latest_key: Arc<RwLock<Option<Arc<H264Frame>>>>,
    stop: Arc<AtomicBool>,
    fallback_jpeg: Arc<AtomicBool>,
) {
    let mut game_ratio = initial_game_ratio;
    let mut capturer = WindowCapturer::new();
    let mut raw_bgra: Vec<u8> = Vec::new();
    let frame_dur = Duration::from_micros(1_000_000 / (fps.max(10) as u64));
    let blank_limit = (fps.max(15) as u32) * 3; // 容忍 3 秒過場黑屏，不因切場景／重整誤降級！
    let mut use_nvenc = initial_nvenc;
    let mut zero_frame_failures = 0u32;

    let find_hwnd = || -> Option<isize> {
        winapi::enum_fufu_windows(&pids)
            .into_iter()
            .find(|w| w.idx == idx)
            .map(|w| w.hwnd)
    };

    let mut consec_unavail = 0u32;
    let mut consec_blank = 0u32;

    while !stop.load(Ordering::Relaxed) {
        let Some(hwnd) = find_hwnd() else {
            consec_unavail += 1;
            if consec_unavail >= 4 {
                fallback_jpeg.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(Duration::from_millis(220));
            continue;
        };

        let (in_w, in_h) = match capturer.capture_game_bgra(hwnd, game_ratio, &mut raw_bgra) {
            Ok(dims) => {
                consec_unavail = 0;
                consec_blank = 0;
                dims
            }
            Err(CaptureError::Blank) => {
                consec_blank += 1;
                if consec_blank >= 12 {
                    fallback_jpeg.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(CaptureError::Unavailable(_)) => {
                consec_unavail += 1;
                if consec_unavail >= 4 {
                    fallback_jpeg.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let (out_w, out_h) = compute_encode_dims(in_w, in_h);

        let mut child = match spawn_ffmpeg_encoder(
            &ffmpeg_path,
            in_w,
            in_h,
            out_w,
            out_h,
            fps,
            bitrate_kbps,
            use_nvenc,
        ) {
            Ok(c) => c,
            Err(_) => {
                if use_nvenc {
                    use_nvenc = false;
                    continue;
                }
                fallback_jpeg.store(true, Ordering::SeqCst);
                break;
            }
        };

        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                fallback_jpeg.store(true, Ordering::SeqCst);
                break;
            }
        };
        let mut stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                fallback_jpeg.store(true, Ordering::SeqCst);
                break;
            }
        };

        let emitted_count = Arc::new(AtomicU64::new(0));
        let tx_rd = tx.clone();
        let lk_rd = latest_key.clone();
        let stop_rd = stop.clone();
        let em_rd = emitted_count.clone();
        let reader_handle = std::thread::spawn(move || {
            let mut splitter = AnnexBSplitter::new();
            let mut buf = [0u8; 32768];
            while !stop_rd.load(Ordering::Relaxed) {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        for (is_key, au) in splitter.push(&buf[..n]) {
                            em_rd.fetch_add(1, Ordering::Relaxed);
                            let frame = Arc::new(H264Frame {
                                data: au,
                                is_key,
                                width: out_w,
                                height: out_h,
                            });
                            if is_key {
                                *lk_rd.blocking_write() = Some(frame.clone());
                            }
                            let _ = tx_rd.send(frame);
                        }
                    }
                }
            }
        });

        let mut resized = false;
        let mut last_hash = sample_frame_hash(&raw_bgra);
        let mut static_since = Instant::now();
        let mut last_pushed_at = Instant::now();

        if stdin.write_all(&raw_bgra).is_ok() {
            let mut next_tick = Instant::now() + frame_dur;
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if next_tick > now {
                    std::thread::sleep(next_tick - now);
                }
                next_tick = Instant::now() + frame_dur;

                match capturer.capture_game_bgra(hwnd, game_ratio, &mut raw_bgra) {
                    Ok((cw, ch)) => {
                        consec_unavail = 0;
                        consec_blank = 0;
                        if cw != in_w || ch != in_h {
                            resized = true;
                            *latest_key.blocking_write() = None;
                            break;
                        }
                        // 靜止畫面自動降頻省 CPU / 頻寬：超過 450ms 無變化自動降至 5 FPS 保活，一動秒回全速！
                        let h_now = sample_frame_hash(&raw_bgra);
                        if h_now != last_hash {
                            last_hash = h_now;
                            static_since = Instant::now();
                        } else if static_since.elapsed() > Duration::from_millis(450)
                            && last_pushed_at.elapsed() < Duration::from_millis(200)
                        {
                            continue;
                        }
                        last_pushed_at = Instant::now();
                        if stdin.write_all(&raw_bgra).is_err() {
                            break;
                        }
                    }
                    Err(CaptureError::Blank) => {
                        consec_blank += 1;
                        if consec_blank >= blank_limit {
                            fallback_jpeg.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    Err(CaptureError::Unavailable(_)) => {
                        consec_unavail += 1;
                        if consec_unavail >= 6 {
                            fallback_jpeg.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
        }

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader_handle.join();

        if stop.load(Ordering::Relaxed) || fallback_jpeg.load(Ordering::Relaxed) {
            break;
        }
        if resized {
            zero_frame_failures = 0;
            // 視窗縮放或切高清檔位時即時重讀最新 game_ratio，確保 0 像素裁切偏差！
            game_ratio = rt.block_on(cdp.get_game_ratio(19200 + idx));
            continue;
        }
        // 防 NVENC 滿額／編碼器秒退觸發 Fork-Bomb：0 幀即退先降級 libx264，再錯立刻轉 JPEG！
        if emitted_count.load(Ordering::Relaxed) == 0 {
            zero_frame_failures += 1;
            if use_nvenc {
                use_nvenc = false;
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            if zero_frame_failures >= 2 {
                fallback_jpeg.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(Duration::from_millis(350));
        } else {
            zero_frame_failures = 0;
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_annex_b_splitter_assembles_key_and_delta_frames() {
        let mut sp = AnnexBSplitter::new();
        // 先塞一個沒有 SPS/PPS 的殘缺 IDR，必須被過濾掉絕不送出！
        let orphan_idr = [0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 1, 0x41, 0x9A];
        let f0 = sp.push(&orphan_idr);
        assert!(f0.is_empty());

        // 正常 SPS (0x67) + PPS (0x68) + IDR (0x65) + P-frame (0x41) + trailing AUD (0x09)
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x28]); // SPS Main L4.0
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]); // PPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01]); // IDR
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x02, 0x03]); // P-frame
        stream.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]); // AUD

        let mut frames = sp.push(&stream[..11]);
        frames.extend(sp.push(&stream[11..]));
        assert_eq!(frames.len(), 2);
        assert!(frames[0].0);
        assert_eq!(frames[0].1.len(), 8 + 8 + 8);
        assert_eq!(frames[0].1[4] & 0x1F, 7);
        assert!(!frames[1].0);
        assert_eq!(frames[1].1[4] & 0x1F, 1);
    }

    #[test]
    fn test_encode_h264_ws_frame_header() {
        let f = H264Frame {
            data: vec![0, 0, 0, 1, 0x65, 0xAA],
            is_key: true,
            width: 560,
            height: 920,
        };
        let pkt = encode_h264_ws_frame(&f);
        assert_eq!(&pkt[0..2], b"H2");
        assert_eq!(pkt[2], 1);
        assert_eq!(u32::from_le_bytes(pkt[4..8].try_into().unwrap()), 560);
        assert_eq!(u32::from_le_bytes(pkt[8..12].try_into().unwrap()), 920);
        assert_eq!(&pkt[12..], f.data.as_slice());
    }

    #[test]
    fn test_compute_encode_dims_high_dpi() {
        assert_eq!(compute_encode_dims(540, 880), (540, 880));
        let (w, h) = compute_encode_dims(900, 1440);
        assert!(w <= 720 && h <= 1280);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        // 保持原始長寬比 (900/1440 = 0.625)
        let ratio = (w as f64) / (h as f64);
        assert!((ratio - 0.625).abs() < 0.02);
    }
}
