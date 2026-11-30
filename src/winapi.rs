use base64::Engine;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, BOOL, HWND, LPARAM, RECT};
use windows_sys::Win32::Security::Cryptography::{
    BCryptGenRandom, CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_UI_FORBIDDEN,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    PROCESS_VM_READ,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetClientRect, GetForegroundWindow, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, MoveWindow, SetForegroundWindow,
    ShowWindow, SystemParametersInfoW, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE,
};

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdcblt: HDC, nflags: u32) -> BOOL;
    fn SetThreadDpiAwarenessContext(
        dpi_context: *mut core::ffi::c_void,
    ) -> *mut core::ffi::c_void;
}

/// RAII 暫時切換目前擷取執行緒為 Per-Monitor DPI Aware v2，離開作用域自動還原：
/// 徹底根治 Windows 125%/150%/200% DPI 縮放螢幕下 `GetClientRect` 回傳縮水邏輯像素、
/// 而 `PrintWindow(PW_RENDERFULLCONTENT)` 卻輸出真實實體像素導致畫面被放大裁切、點不中按鈕的致命問題！
struct ThreadDpiAwareGuard {
    prev: *mut core::ffi::c_void,
}

impl ThreadDpiAwareGuard {
    fn enter_pm_v2() -> Self {
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = (DPI_AWARENESS_CONTEXT)-4
        let prev = unsafe { SetThreadDpiAwarenessContext((-4isize) as *mut core::ffi::c_void) };
        Self { prev }
    }
}

impl Drop for ThreadDpiAwareGuard {
    fn drop(&mut self) {
        if !self.prev.is_null() {
            unsafe {
                let _ = SetThreadDpiAwarenessContext(self.prev);
            }
        }
    }
}

#[link(name = "gdi32")]
extern "system" {
    fn GdiFlush() -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(lp_job_attributes: *const core::ffi::c_void, lp_name: *const u16) -> *mut core::ffi::c_void;
    fn SetInformationJobObject(
        h_job: *mut core::ffi::c_void,
        job_object_info_class: u32,
        lp_job_object_info: *const core::ffi::c_void,
        cb_job_object_info_length: u32,
    ) -> BOOL;
    fn AssignProcessToJobObject(
        h_job: *mut core::ffi::c_void,
        h_process: *mut core::ffi::c_void,
    ) -> BOOL;
}

#[repr(C)]
struct JobObjectBasicLimitInfo {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
struct JobObjectExtendedLimitInfo {
    basic_limit_information: JobObjectBasicLimitInfo,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

/// 單例 Windows Job Object（啟用 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE）：
/// 綁定 ffmpeg.exe 與 cloudflared.exe，無論主程式正常退出或強制崩潰，OS 核心 100% 同步清理所有子進程！
fn kill_on_close_job() -> *mut core::ffi::c_void {
    use std::sync::OnceLock;
    static JOB: OnceLock<usize> = OnceLock::new();
    *JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(null(), null());
        if h.is_null() {
            return 0;
        }
        let mut info: JobObjectExtendedLimitInfo = std::mem::zeroed();
        info.basic_limit_information.limit_flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        let ok = SetInformationJobObject(
            h,
            9, // JobObjectExtendedLimitInformation
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JobObjectExtendedLimitInfo>() as u32,
        );
        if ok == 0 {
            CloseHandle(h as _);
            return 0;
        }
        h as usize
    }) as *mut core::ffi::c_void
}

/// 將附屬子進程（如 ffmpeg.exe / cloudflared.exe）納入 Job Object，杜絕孤兒進程殘留
pub fn assign_pid_to_kill_job(pid: u32) {
    if pid == 0 {
        return;
    }
    let job = kill_on_close_job();
    if job.is_null() {
        return;
    }
    // PROCESS_SET_QUOTA (0x0100) | PROCESS_TERMINATE (0x0001)
    unsafe {
        let h_proc = OpenProcess(0x0100 | PROCESS_TERMINATE, 0, pid);
        if !h_proc.is_null() {
            let _ = AssignProcessToJobObject(job, h_proc as *mut core::ffi::c_void);
            CloseHandle(h_proc);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    Blank,
    Unavailable(String),
}

/// 🦊 芙芙Link v5.0：零遮擋高速原生視窗擷取器（嚴格遵守 Win32 GDI 退選契約，零 Handle 洩漏，自動按真實 game_ratio 比例裁掉右側工具欄！）
pub struct WindowCapturer {
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_bmp: *mut core::ffi::c_void,
    bits: *mut u8,
    buf_w: i32,
    buf_h: i32,
}

impl WindowCapturer {
    pub fn new() -> Self {
        Self {
            mem_dc: null_mut(),
            hbmp: null_mut(),
            old_bmp: null_mut(),
            bits: null_mut(),
            buf_w: 0,
            buf_h: 0,
        }
    }

    fn ensure_surface(&mut self, screen_dc: HDC, w: i32, h: i32) -> Result<(), String> {
        if self.mem_dc.is_null() {
            self.mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
            if self.mem_dc.is_null() {
                return Err("CreateCompatibleDC 失敗".to_string());
            }
        }
        if self.buf_w == w && self.buf_h == h && !self.hbmp.is_null() && !self.bits.is_null() {
            return Ok(());
        }
        if !self.hbmp.is_null() {
            unsafe {
                if !self.old_bmp.is_null() {
                    SelectObject(self.mem_dc, self.old_bmp as _);
                }
                DeleteObject(self.hbmp as _);
            }
            self.hbmp = null_mut();
            self.bits = null_mut();
            self.buf_w = 0;
            self.buf_h = 0;
        }
        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down BGRA
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB as u32,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits_ptr: *mut core::ffi::c_void = null_mut();
        let hbmp = unsafe {
            CreateDIBSection(
                self.mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_ptr,
                null_mut(),
                0,
            )
        };
        if hbmp.is_null() || bits_ptr.is_null() {
            return Err("CreateDIBSection 失敗".to_string());
        }
        let prev = unsafe { SelectObject(self.mem_dc, hbmp as _) };
        if self.old_bmp.is_null() && !prev.is_null() {
            self.old_bmp = prev as *mut core::ffi::c_void;
        }
        self.hbmp = hbmp;
        self.bits = bits_ptr as *mut u8;
        self.buf_w = w;
        self.buf_h = h;
        Ok(())
    }

    /// 擷取指定視窗的純遊戲區 BGRA 幀（自動套用 Per-Monitor DPI Aware v2 取得真實實體像素並依 game_ratio 裁掉右側工具欄，100%~200% 縮放皆 0 裁切、0 錯位！）
    pub fn capture_game_bgra(
        &mut self,
        hwnd_raw: isize,
        game_ratio: f64,
        out_buf: &mut Vec<u8>,
    ) -> Result<(u32, u32), CaptureError> {
        let _dpi_guard = ThreadDpiAwareGuard::enter_pm_v2();
        let hwnd = hwnd_raw as HWND;
        if hwnd.is_null() {
            return Err(CaptureError::Unavailable("無效視窗".to_string()));
        }
        unsafe {
            if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                return Err(CaptureError::Unavailable("視窗已最小化或隱藏".to_string()));
            }
        }
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(hwnd, &mut rc) } == 0 {
            return Err(CaptureError::Unavailable("GetClientRect 失敗".to_string()));
        }
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w < 120 || h < 120 || w > 7680 || h > 4320 {
            return Err(CaptureError::Unavailable(format!("視窗尺寸異常: {}x{}", w, h)));
        }

        let hdc_win = unsafe { GetDC(hwnd) };
        if hdc_win.is_null() {
            return Err(CaptureError::Unavailable("GetDC 失敗".to_string()));
        }
        let prep = self.ensure_surface(hdc_win, w, h);
        unsafe { ReleaseDC(hwnd, hdc_win) };
        prep.map_err(CaptureError::Unavailable)?;

        // PW_CLIENTONLY (1) | PW_RENDERFULLCONTENT (2) = 3：直接讀取 DWM GPU 合成內容，視窗被蓋住也能清晰擷取！
        let ok = unsafe { PrintWindow(hwnd, self.mem_dc, 3) };
        if ok == 0 {
            return Err(CaptureError::Unavailable("PrintWindow 失敗".to_string()));
        }
        unsafe { GdiFlush() };

        let ratio = if game_ratio.is_finite() && game_ratio > 0.5 && game_ratio <= 1.0 {
            game_ratio
        } else {
            ((w as f64 - 44.0) / (w as f64)).clamp(0.5, 1.0)
        };
        let crop_w = ((((w as f64) * ratio).round() as i32).clamp(100, w) as u32) & !1;
        let crop_h = (h as u32) & !1;
        let src_stride = (w as usize) * 4;
        let dst_stride = (crop_w as usize) * 4;
        let total = dst_stride * (crop_h as usize);
        out_buf.resize(total, 0);

        let src_slice = unsafe { std::slice::from_raw_parts(self.bits, src_stride * (h as usize)) };
        for y in 0..(crop_h as usize) {
            let s_off = y * src_stride;
            let d_off = y * dst_stride;
            out_buf[d_off..d_off + dst_stride]
                .copy_from_slice(&src_slice[s_off..s_off + dst_stride]);
        }

        // 抽樣檢查是否整張純黑（過場黑屏由外層容忍數秒，與視窗隱藏分開處理！）
        let step = (total / 32).max(4) & !3;
        let mut non_black = 0usize;
        let mut pos = 0usize;
        while pos + 3 < total {
            if out_buf[pos] != 0 || out_buf[pos + 1] != 0 || out_buf[pos + 2] != 0 {
                non_black += 1;
                break;
            }
            pos += step;
        }
        if non_black == 0 {
            return Err(CaptureError::Blank);
        }
        Ok((crop_w, crop_h))
    }
}

impl Drop for WindowCapturer {
    fn drop(&mut self) {
        if !self.mem_dc.is_null() {
            unsafe {
                if !self.old_bmp.is_null() {
                    SelectObject(self.mem_dc, self.old_bmp as _);
                }
                if !self.hbmp.is_null() {
                    DeleteObject(self.hbmp as _);
                }
                DeleteDC(self.mem_dc);
            }
        } else if !self.hbmp.is_null() {
            unsafe { DeleteObject(self.hbmp as _) };
        }
    }
}

#[derive(Debug, Clone)]
pub struct FufuWindowInfo {
    pub idx: u16,
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
}

#[derive(Debug, Clone, Copy)]
pub struct WinRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 原子寫入檔案（每呼叫獨立 PID+序號 `.tmp` 再替換，杜絕多執行緒並發寫 manifest_poc.json 互相撕裂！）
pub fn atomic_write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!(
        "{}.{}.{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("dat"),
        std::process::id(),
        seq
    ));
    fs::write(&tmp, content)?;
    if fs::rename(&tmp, path).is_err() {
        // Windows 若目標檔短暫被讀鎖住，退回 copy + remove tmp
        let res = fs::copy(&tmp, path);
        let _ = fs::remove_file(&tmp);
        res?;
    }
    Ok(())
}

/// 使用 Windows DPAPI 加密字串（綁定目前 Windows 使用者帳號，本機磁碟不再存明文帳密/API Key）
pub fn dpapi_encrypt(plain: &str) -> Result<String, String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    if plain.starts_with("dpapi:") {
        return Ok(plain.to_string());
    }
    let bytes = plain.as_bytes();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            null(),
            null(),
            null_mut(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return Err("DPAPI 加密失敗".to_string());
    }
    let enc = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let b64 = base64::engine::general_purpose::STANDARD.encode(enc);
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    Ok(format!("dpapi:{}", b64))
}

/// 使用 Windows DPAPI 解密（向下相容舊明文，非 dpapi: 開頭原樣返回）
pub fn dpapi_decrypt(stored: &str) -> String {
    let rest = match stored.strip_prefix("dpapi:") {
        Some(r) => r,
        None => return stored.to_string(),
    };
    let raw = match base64::engine::general_purpose::STANDARD.decode(rest) {
        Ok(b) => b,
        Err(_) => return String::new(),
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            null_mut(),
            null(),
            null_mut(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return String::new();
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let plain = String::from_utf8_lossy(slice).to_string();
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    plain
}

/// 使用 Windows CNG (`BCryptGenRandom`) 取得 CSPRNG 位元組。
/// 安全 token／PIN 一律走這裡；失敗時回傳 Err，呼叫端必須 fail closed（不可退回可預測值）。
pub fn secure_random_bytes(len: usize) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; len];
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG = 0x00000002
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            buf.as_mut_ptr(),
            len as u32,
            0x0000_0002,
        )
    };
    if status < 0 {
        return Err(format!("BCryptGenRandom failed: 0x{:08X}", status));
    }
    Ok(buf)
}

/// 產生無取模偏差的英數字 token（A-Z a-z 0-9）。
pub fn random_alphanumeric(len: usize) -> Result<String, String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(len);
    while out.len() < len {
        for b in secure_random_bytes(64)? {
            // 248 = 62 * 4，只接受 < 248 以避免 modulo bias
            if b < 248 {
                out.push(ALPHABET[(b % 62) as usize] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// 產生無取模偏差的數字 PIN。
pub fn random_digits(len: usize) -> Result<String, String> {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        for b in secure_random_bytes(64)? {
            // 250 = 10 * 25，只接受 < 250 以避免 modulo bias
            if b < 250 {
                out.push((b'0' + (b % 10)) as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// 取得主螢幕可用工作區（扣除工作列），< 0.1ms 原生 Win32 呼叫
pub fn primary_work_area() -> WinRect {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut _, 0);
    }
    WinRect {
        x: r.left,
        y: r.top,
        w: (r.right - r.left).max(800),
        h: (r.bottom - r.top).max(600),
    }
}

/// 解析芙芙遊戲主視窗標題 `[#003 IP1] ...` 中的台號（嚴格排除 `🦊 #003 芙芙工具面板` 懸浮窗！）
pub fn parse_idx_from_title(title: &str) -> Option<u16> {
    let rest = title.strip_prefix("[#")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u16>().ok()
}

/// 解析目前前景活躍的芙芙台號：包含主遊戲視窗 `[#003 ...]` 以及對應懸浮工具窗 `🦊 #003 芙芙工具面板`（避免操作面板時遊戲被降幀）
pub fn parse_active_idx_from_title(title: &str) -> Option<u16> {
    if let Some(id) = parse_idx_from_title(title) {
        return Some(id);
    }
    if title.contains("芙芙工具面板") {
        if let Some(pos) = title.find('#') {
            let digits: String = title[pos + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if !digits.is_empty() {
                return digits.parse::<u16>().ok();
            }
        }
    }
    None
}

/// 毫秒級原生查詢目前 Windows 前景焦點是否落在某台芙芙遊戲視窗（或對應懸浮工具面板）
pub fn foreground_fufu_idx(known_pids: &HashMap<u16, u32>) -> Option<u16> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut title_buf = [0u16; 256];
        let t_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        if t_len > 0 {
            let title = String::from_utf16_lossy(&title_buf[..t_len as usize]);
            if title.contains("芙芙多開器") {
                return None;
            }
            if let Some(id) = parse_active_idx_from_title(&title) {
                return Some(id);
            }
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 {
            // 僅當該 PID 唯一對應單一台號（非共享 GPU 池）才允許以 PID 回退，避免聚焦同池 #002 卻誤判為 #001！
            let mut matched: Option<u16> = None;
            let mut multi = false;
            for (&idx, &kpid) in known_pids {
                if kpid == pid {
                    if matched.is_some() {
                        multi = true;
                        break;
                    }
                    matched = Some(idx);
                }
            }
            if !multi {
                return matched;
            }
        }
        None
    }
}

struct EnumCtx {
    pid_to_idx: HashMap<u32, u16>,
    found: HashMap<u16, FufuWindowInfo>,
}

unsafe extern "system" fn enum_fufu_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut EnumCtx);
    let mut cls_buf = [0u16; 64];
    let cls_len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
    if cls_len <= 0 {
        return 1;
    }
    let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
    if cls != "Chrome_WidgetWin_1" {
        return 1;
    }

    let mut title_buf = [0u16; 256];
    let t_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
    if t_len <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&title_buf[..t_len as usize]);
    // 嚴格排除獨立懸浮工具面板與多開器主控台
    if title.contains("芙芙工具面板") || title.contains("芙芙多開器") {
        return 1;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 {
        return 1;
    }

    let idx = parse_idx_from_title(&title).or_else(|| ctx.pid_to_idx.get(&pid).copied());
    if let Some(id) = idx {
        // 優先保留已帶 `[#NNN` 標籤的主遊戲視窗
        let replace = match ctx.found.get(&id) {
            None => true,
            Some(old) => !old.title.starts_with("[#") && title.starts_with("[#"),
        };
        if replace {
            ctx.found.insert(
                id,
                FufuWindowInfo {
                    idx: id,
                    hwnd: hwnd as isize,
                    pid,
                    title,
                },
            );
        }
    }
    1
}

/// 毫秒級原生列舉全部芙芙遊戲主視窗（含老闆鍵隱藏中的視窗，零 PowerShell！）
pub fn enum_fufu_windows(known_pids: &HashMap<u16, u32>) -> Vec<FufuWindowInfo> {
    let mut pid_cnt: HashMap<u32, usize> = HashMap::new();
    for &pid in known_pids.values() {
        *pid_cnt.entry(pid).or_insert(0) += 1;
    }
    // 僅對獨佔 PID（非共享 GPU 池）啟用 PID 回退，徹底杜絕同池未改標題視窗互相搶占 idx！
    let mut pid_to_idx = HashMap::new();
    for (&idx, &pid) in known_pids {
        if *pid_cnt.get(&pid).unwrap_or(&0) == 1 {
            pid_to_idx.insert(pid, idx);
        }
    }
    let mut ctx = EnumCtx {
        pid_to_idx,
        found: HashMap::new(),
    };
    unsafe {
        EnumWindows(Some(enum_fufu_windows_cb), &mut ctx as *mut EnumCtx as LPARAM);
    }
    let mut list: Vec<FufuWindowInfo> = ctx.found.into_values().collect();
    list.sort_by_key(|x| x.idx);
    list
}

pub fn restore_and_front(hwnd: isize) {
    unsafe {
        ShowWindow(hwnd as HWND, SW_RESTORE);
        SetForegroundWindow(hwnd as HWND);
    }
}

pub fn set_window_visible(hwnd: isize, show: bool) {
    unsafe {
        ShowWindow(hwnd as HWND, if show { SW_RESTORE } else { SW_HIDE });
    }
}

pub fn move_window(hwnd: isize, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        ShowWindow(hwnd as HWND, SW_RESTORE);
        MoveWindow(hwnd as HWND, x, y, w, h, 1);
    }
}

pub fn get_window_rect(hwnd: isize) -> Option<WinRect> {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe { GetWindowRect(hwnd as HWND, &mut r) };
    if ok == 0 {
        return None;
    }
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    if w > 100 && h > 100 {
        Some(WinRect {
            x: r.left,
            y: r.top,
            w,
            h,
        })
    } else {
        None
    }
}

fn query_pid_ram_bytes(pid: u32) -> u64 {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h.is_null() {
            return 0;
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb);
        CloseHandle(h);
        if ok != 0 {
            pmc.WorkingSetSize as u64
        } else {
            0
        }
    }
}

/// 透過 ToolHelp Snapshot 建立父子進程樹，毫秒級統計每台芙芙實例（主進程＋所有子行程）的總 RAM (MB)！
pub fn query_ram_mb_by_idx(known_pids: &HashMap<u16, u32>) -> HashMap<u16, f64> {
    let wins = enum_fufu_windows(known_pids);
    let mut idx_to_root_pid: HashMap<u16, u32> = HashMap::new();
    let mut win_pids: HashSet<u32> = HashSet::new();
    for w in wins {
        win_pids.insert(w.pid);
        idx_to_root_pid.insert(w.idx, w.pid);
    }
    // 僅對尚未抓到視窗且非共享池殘留的獨立進程補入 known_pids，避免手動關掉 #001 後同池分母多算導致 RAM 少報！
    for (&idx, &pid) in known_pids {
        if !idx_to_root_pid.contains_key(&idx) && !win_pids.contains(&pid) {
            idx_to_root_pid.insert(idx, pid);
        }
    }
    if idx_to_root_pid.is_empty() {
        return HashMap::new();
    }

    // 單次 ToolHelp 快照掃描所有進程 (pid -> ppid)
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if !snap.is_null() && snap as isize != -1 {
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    children
                        .entry(pe.th32ParentProcessID)
                        .or_default()
                        .push(pe.th32ProcessID);
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }

    // 統計同一個主進程 root_pid 下共有幾台遊戲視窗共享（分組共享 GPU 池時 5 台共享 1 顆進程樹，均攤避免重複計算！）
    let mut pid_share_cnt: HashMap<u32, usize> = HashMap::new();
    for &root_pid in idx_to_root_pid.values() {
        *pid_share_cnt.entry(root_pid).or_insert(0) += 1;
    }

    let mut pid_total_bytes_cache: HashMap<u32, u64> = HashMap::new();
    let mut out = HashMap::new();
    for (idx, root_pid) in idx_to_root_pid {
        let total_bytes = *pid_total_bytes_cache.entry(root_pid).or_insert_with(|| {
            let mut stack = vec![root_pid];
            let mut visited = HashSet::new();
            let mut sum: u64 = 0;
            while let Some(p) = stack.pop() {
                if !visited.insert(p) {
                    continue;
                }
                sum += query_pid_ram_bytes(p);
                if let Some(ch) = children.get(&p) {
                    for &c in ch {
                        stack.push(c);
                    }
                }
            }
            sum
        });
        let share = (*pid_share_cnt.get(&root_pid).unwrap_or(&1)).max(1) as f64;
        let mb = (total_bytes as f64) / (1024.0 * 1024.0) / share;
        if mb > 0.1 {
            out.insert(idx, (mb * 10.0).round() / 10.0);
        }
    }
    out
}

/// 內部共用：驗證根行程名屬於白名單後，原生終止整棵子行程樹（徹底杜絕 Windows PID 重用誤殺系統行程！）
fn kill_process_tree_allowed(root_pid: u32, allowed_exes: &[&str]) -> usize {
    if root_pid == 0 {
        return 0;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut root_exe_ok = false;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if !snap.is_null() && snap as isize != -1 {
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    if pe.th32ProcessID == root_pid {
                        let nul = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                        let exe = String::from_utf16_lossy(&pe.szExeFile[..nul]).to_ascii_lowercase();
                        root_exe_ok = allowed_exes.iter().any(|&a| exe == a);
                    }
                    children
                        .entry(pe.th32ParentProcessID)
                        .or_default()
                        .push(pe.th32ProcessID);
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }
    if !root_exe_ok {
        return 0;
    }
    let mut stack = vec![root_pid];
    let mut visited = HashSet::new();
    let mut killed = 0usize;
    while let Some(p) = stack.pop() {
        if !visited.insert(p) {
            continue;
        }
        if let Some(ch) = children.get(&p) {
            for &c in ch {
                stack.push(c);
            }
        }
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, p);
            if !h.is_null() {
                if TerminateProcess(h, 1) != 0 {
                    killed += 1;
                }
                CloseHandle(h);
            }
        }
    }
    killed
}

/// 原生終止瀏覽器主進程及其全部子行程樹（僅限 chrome/chrome_igpu/msedge/chromium）
pub fn kill_process_tree(root_pid: u32) -> usize {
    kill_process_tree_allowed(
        root_pid,
        &["chrome.exe", "chrome_igpu.exe", "msedge.exe", "chromium.exe"],
    )
}

/// 原生終止自動化腳本腳本進程樹（僅限 python/powershell/cmd）
pub fn kill_script_process_tree(root_pid: u32) -> usize {
    kill_process_tree_allowed(
        root_pid,
        &["python.exe", "pythonw.exe", "py.exe", "powershell.exe", "pwsh.exe", "cmd.exe"],
    )
}

// ====== 腳本暫停／續跑（凍結整棵腳本進程樹，保留 Python 記憶體狀態） ======
const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

#[link(name = "ntdll")]
extern "system" {
    fn NtSuspendProcess(process_handle: *mut core::ffi::c_void) -> i32;
    fn NtResumeProcess(process_handle: *mut core::ffi::c_void) -> i32;
}

/// 收集腳本根行程與其全部子孫行程（僅限 python/powershell/cmd，杜絕 PID 重用誤凍結其他程式）。
fn script_process_tree(root_pid: u32) -> Option<Vec<u32>> {
    if root_pid == 0 {
        return None;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut root_exe_ok = false;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if !snap.is_null() && snap as isize != -1 {
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    if pe.th32ProcessID == root_pid {
                        let nul = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                        let exe = String::from_utf16_lossy(&pe.szExeFile[..nul]).to_ascii_lowercase();
                        root_exe_ok = matches!(
                            exe.as_str(),
                            "python.exe" | "pythonw.exe" | "py.exe" | "powershell.exe" | "pwsh.exe" | "cmd.exe"
                        );
                    }
                    children
                        .entry(pe.th32ParentProcessID)
                        .or_default()
                        .push(pe.th32ProcessID);
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }
    if !root_exe_ok {
        return None;
    }

    let mut order = Vec::new();
    let mut stack = vec![root_pid];
    let mut visited = HashSet::new();
    while let Some(p) = stack.pop() {
        if !visited.insert(p) {
            continue;
        }
        order.push(p);
        if let Some(ch) = children.get(&p) {
            for &c in ch {
                stack.push(c);
            }
        }
    }
    Some(order)
}

/// 凍結腳本進程樹（含子行程）；回傳實際凍結成功的 pid 清單（根行程一定排在前面）。
pub fn suspend_script_process_tree(root_pid: u32) -> Vec<u32> {
    let Some(tree) = script_process_tree(root_pid) else {
        return Vec::new();
    };
    let mut suspended = Vec::new();
    for pid in tree {
        let ok = unsafe {
            let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
            if h.is_null() {
                false
            } else {
                let status = NtSuspendProcess(h);
                CloseHandle(h);
                status >= 0
            }
        };
        if ok {
            suspended.push(pid);
        } else if pid == root_pid {
            // 根行程凍結失敗就不要留下半套子行程。
            if !suspended.is_empty() {
                let _ = resume_script_process_tree(&suspended);
            }
            return Vec::new();
        }
    }
    // 第二輪：根行程已凍結後，重新掃描補抓「快照後、根被 suspend 前」才生成的子行程。
    for _ in 0..2 {
        let Some(tree) = script_process_tree(root_pid) else { break };
        let mut added = false;
        for pid in tree {
            if suspended.contains(&pid) {
                continue;
            }
            let ok = unsafe {
                let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
                if h.is_null() {
                    false
                } else {
                    let status = NtSuspendProcess(h);
                    CloseHandle(h);
                    status >= 0
                }
            };
            if ok {
                suspended.push(pid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    suspended
}

/// 解凍「暫停當下」實際凍結的同一批 pid；回傳成功續跑的 pid 清單。
pub fn resume_script_process_tree(pids: &[u32]) -> Vec<u32> {
    let mut resumed = Vec::new();
    for &pid in pids {
        unsafe {
            let h = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
            if !h.is_null() {
                if NtResumeProcess(h) >= 0 {
                    resumed.push(pid);
                }
                CloseHandle(h);
            }
        }
    }
    resumed
}

/// 強制終止指定 pid（用於收掉暫停期間與根行程失去連結的孤兒子行程）。
/// 先以 ToolHelp 快照驗證目標執行檔名屬於腳本白名單，防止 PID 重用誤殺其他程式。
pub fn terminate_pids(pids: &[u32]) -> usize {
    if pids.is_empty() {
        return 0;
    }
    let want: HashSet<u32> = pids.iter().copied().filter(|&p| p != 0).collect();
    if want.is_empty() {
        return 0;
    }
    let mut allowed: Vec<u32> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if !snap.is_null() && snap as isize != -1 {
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    if want.contains(&pe.th32ProcessID) {
                        let nul = pe
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(pe.szExeFile.len());
                        let exe = String::from_utf16_lossy(&pe.szExeFile[..nul])
                            .to_ascii_lowercase();
                        if matches!(
                            exe.as_str(),
                            "python.exe"
                                | "pythonw.exe"
                                | "py.exe"
                                | "powershell.exe"
                                | "pwsh.exe"
                                | "cmd.exe"
                        ) {
                            allowed.push(pe.th32ProcessID);
                        }
                    }
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }
    let mut count = 0usize;
    for pid in allowed {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                if TerminateProcess(h, 1) != 0 {
                    count += 1;
                }
                CloseHandle(h);
            }
        }
    }
    count
}

#[allow(dead_code)]
pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

// ====== Windows 工作列圖標自動合併（原生 COM IPropertyStore / PKEY_AppUserModel_ID）======
#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct PropertyKey {
    fmtid: Guid,
    pid: u32,
}

#[repr(C)]
struct PropVariantLpwstr {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    pwsz_val: *const u16,
    _pad: usize,
}

#[repr(C)]
struct IPropertyStoreVtbl {
    query_interface: unsafe extern "system" fn(*mut std::ffi::c_void, *const Guid, *mut *mut std::ffi::c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    get_count: unsafe extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32,
    get_at: unsafe extern "system" fn(*mut std::ffi::c_void, u32, *mut PropertyKey) -> i32,
    get_value: unsafe extern "system" fn(*mut std::ffi::c_void, *const PropertyKey, *mut PropVariantLpwstr) -> i32,
    set_value: unsafe extern "system" fn(*mut std::ffi::c_void, *const PropertyKey, *const PropVariantLpwstr) -> i32,
    commit: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32,
}

#[repr(C)]
struct IPropertyStore {
    vtbl: *const IPropertyStoreVtbl,
}

const IID_IPROPERTYSTORE: Guid = Guid {
    data1: 0x886d_8eeb,
    data2: 0x8cf2,
    data3: 0x4446,
    data4: [0x8d, 0x02, 0xcd, 0xba, 0x1d, 0xbd, 0xcf, 0x99],
};

const PKEY_APP_USER_MODEL_ID: PropertyKey = PropertyKey {
    fmtid: Guid {
        data1: 0x9f4c_2855,
        data2: 0x9f79,
        data3: 0x4b39,
        data4: [0xa8, 0xd0, 0xe1, 0xd4, 0x2d, 0xe1, 0xd5, 0xf3],
    },
    pid: 5,
};

const VT_LPWSTR: u16 = 31;
const COINIT_APARTMENTTHREADED: u32 = 0x2;

#[link(name = "shell32")]
extern "system" {
    fn SHGetPropertyStoreForWindow(
        hwnd: HWND,
        riid: *const Guid,
        ppv: *mut *mut std::ffi::c_void,
    ) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(pv_reserved: *mut std::ffi::c_void, dw_coinit: u32) -> i32;
    fn CoUninitialize();
}

/// 設定單一視窗的 Windows AppUserModelID：相同 AUMID 的視窗會被 Windows 工作列自動整合成單一圖標群組！
pub fn set_window_aumid(hwnd: isize, aumid: &str) -> bool {
    let wide = to_wide(aumid);
    unsafe {
        let init_hr = CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED);
        let need_uninit = init_hr == 0 || init_hr == 1; // S_OK or S_FALSE
        let mut raw_store: *mut std::ffi::c_void = null_mut();
        let hr = SHGetPropertyStoreForWindow(hwnd as HWND, &IID_IPROPERTYSTORE, &mut raw_store);
        let ok = if hr >= 0 && !raw_store.is_null() {
            let store = raw_store as *mut IPropertyStore;
            let vtbl = &*(*store).vtbl;
            let pv = PropVariantLpwstr {
                vt: VT_LPWSTR,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                pwsz_val: wide.as_ptr(),
                _pad: 0,
            };
            let hr1 = (vtbl.set_value)(raw_store, &PKEY_APP_USER_MODEL_ID, &pv);
            let hr2 = if hr1 >= 0 {
                (vtbl.commit)(raw_store)
            } else {
                hr1
            };
            (vtbl.release)(raw_store);
            hr1 >= 0 && hr2 >= 0
        } else {
            false
        };
        if need_uninit {
            CoUninitialize();
        }
        ok
    }
}

struct TaskbarEnumCtx {
    pid_to_idx: HashMap<u32, u16>,
    game_hwnds: Vec<isize>,
    ctrl_hwnds: Vec<isize>,
}

unsafe extern "system" fn enum_taskbar_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut TaskbarEnumCtx);
    let mut cls_buf = [0u16; 64];
    let cls_len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
    if cls_len <= 0 {
        return 1;
    }
    let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
    if cls != "Chrome_WidgetWin_1" {
        return 1;
    }
    let mut title_buf = [0u16; 256];
    let t_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
    if t_len <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&title_buf[..t_len as usize]);
    if title.contains("芙芙多開器") || title.contains("芙芙工具面板") {
        ctx.ctrl_hwnds.push(hwnd as isize);
        return 1;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if parse_idx_from_title(&title).is_some() || (pid != 0 && ctx.pid_to_idx.contains_key(&pid)) {
        ctx.game_hwnds.push(hwnd as isize);
    }
    1
}

/// 將全部芙芙遊戲小視窗合併成工作列「單一遊戲群組圖標」，並將多開器／工具面板合併成「單一控台圖標」（像雷電一樣乾淨！）
/// - `only_new`: 若傳入 Some(seen_set)，只對新出現的 HWND 套用，背景輪詢近乎 0 耗電；傳 None 則強制重掃全部視窗。
pub fn group_fufu_taskbar_windows(
    known_pids: &HashMap<u16, u32>,
    mut only_new: Option<&mut HashSet<isize>>,
) -> usize {
    let mut pid_to_idx = HashMap::new();
    for (&idx, &pid) in known_pids {
        pid_to_idx.insert(pid, idx);
    }
    let mut ctx = TaskbarEnumCtx {
        pid_to_idx,
        game_hwnds: Vec::new(),
        ctrl_hwnds: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(enum_taskbar_cb), &mut ctx as *mut TaskbarEnumCtx as LPARAM);
    }

    let mut applied = 0usize;
    let mut alive_set = HashSet::new();

    for hwnd in ctx.game_hwnds {
        alive_set.insert(hwnd);
        let need = match only_new.as_mut() {
            Some(seen) => seen.insert(hwnd),
            None => true,
        };
        if need && set_window_aumid(hwnd, "FufuBrowser.GameWindows") {
            applied += 1;
        }
    }
    for hwnd in ctx.ctrl_hwnds {
        alive_set.insert(hwnd);
        let need = match only_new.as_mut() {
            Some(seen) => seen.insert(hwnd),
            None => true,
        };
        if need && set_window_aumid(hwnd, "FufuBrowser.ControlCenter") {
            applied += 1;
        }
    }

    // 清理已關閉視窗的舊 HWND 記錄，避免集合隨時間成長
    if let Some(seen) = only_new {
        seen.retain(|h| alive_set.contains(h));
    }
    applied
}

// ====== 原生硬體自動偵測（DXGI 真 64-bit 顯存 + GlobalMemoryStatusEx）與內顯登錄檔零設定 ======

#[derive(Debug, Clone, Serialize)]
pub struct GpuInfo {
    pub name: String,
    pub vendor: String,
    pub vendor_id: u32,
    pub dedicated_vram_mb: u64,
    pub shared_mem_mb: u64,
    pub is_igpu: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HardwareProfile {
    pub cpu_threads: usize,
    pub total_ram_gb: f64,
    pub avail_ram_gb: f64,
    pub gpus: Vec<GpuInfo>,
    pub has_igpu: bool,
    pub has_dgpu: bool,
    pub dual_gpu_ready: bool,
    pub igpu_name: String,
    pub dgpu_name: String,
    pub dgpu_vram_mb: u64,
    pub recommended_preset: String,
    pub recommend_title: String,
    pub recommend_reason: String,
}

#[repr(C)]
struct MemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
}

#[repr(C)]
struct DxgiAdapterDesc1 {
    description: [u16; 128],
    vendor_id: u32,
    device_id: u32,
    sub_sys_id: u32,
    revision: u32,
    dedicated_video_memory: usize,
    dedicated_system_memory: usize,
    shared_system_memory: usize,
    adapter_luid: [u32; 2],
    flags: u32,
}

#[repr(C)]
struct IDxgiFactory1Vtbl {
    query_interface: unsafe extern "system" fn(*mut std::ffi::c_void, *const Guid, *mut *mut std::ffi::c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    set_private_data: *const std::ffi::c_void,
    set_private_data_interface: *const std::ffi::c_void,
    get_private_data: *const std::ffi::c_void,
    get_parent: *const std::ffi::c_void,
    enum_adapters: *const std::ffi::c_void,
    make_window_association: *const std::ffi::c_void,
    get_window_association: *const std::ffi::c_void,
    create_swap_chain: *const std::ffi::c_void,
    create_software_adapter: *const std::ffi::c_void,
    enum_adapters1: unsafe extern "system" fn(*mut std::ffi::c_void, u32, *mut *mut std::ffi::c_void) -> i32,
    is_current: *const std::ffi::c_void,
}

#[repr(C)]
struct IDxgiFactory1 {
    vtbl: *const IDxgiFactory1Vtbl,
}

#[repr(C)]
struct IDxgiAdapter1Vtbl {
    query_interface: unsafe extern "system" fn(*mut std::ffi::c_void, *const Guid, *mut *mut std::ffi::c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    set_private_data: *const std::ffi::c_void,
    set_private_data_interface: *const std::ffi::c_void,
    get_private_data: *const std::ffi::c_void,
    get_parent: *const std::ffi::c_void,
    enum_outputs: *const std::ffi::c_void,
    get_desc: *const std::ffi::c_void,
    check_interface_support: *const std::ffi::c_void,
    get_desc1: unsafe extern "system" fn(*mut std::ffi::c_void, *mut DxgiAdapterDesc1) -> i32,
}

#[repr(C)]
struct IDxgiAdapter1 {
    vtbl: *const IDxgiAdapter1Vtbl,
}

const IID_IDXGIFACTORY1: Guid = Guid {
    data1: 0x770a_ae78,
    data2: 0xf26f,
    data3: 0x4dba,
    data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
};

const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;

#[link(name = "dxgi")]
extern "system" {
    fn CreateDXGIFactory1(riid: *const Guid, pp_factory: *mut *mut std::ffi::c_void) -> i32;
}

fn classify_gpu_is_igpu(name: &str, vendor_id: u32, dedicated_vram_mb: u64) -> bool {
    let low = name.to_ascii_lowercase();
    match vendor_id {
        // Intel UHD / Iris / HD Graphics（排除獨立顯卡 Intel Arc）
        0x8086 => !low.contains("arc"),
        // AMD 內顯：Radeon(TM) Graphics / Radeon Graphics / Vega APU / 680M/780M/880M/890M，
        // 或小於 2.5GB 專屬記憶體且非 RX / FirePro / Pro 獨顯
        0x1002 => {
            if low.contains("rx ") || low.contains("r9 ") || low.contains("r7 ") || low.contains("firepro") {
                return false;
            }
            low.contains("radeon(tm) graphics")
                || low.contains("radeon graphics")
                || low.contains("vega")
                || low.contains("680m")
                || low.contains("780m")
                || low.contains("880m")
                || low.contains("890m")
                || dedicated_vram_mb <= 2560
        }
        // NVIDIA 皆為獨顯
        0x10DE => false,
        _ => dedicated_vram_mb <= 1024,
    }
}

/// 透過原生 DXGI 列舉本機真實硬體顯卡（64-bit 精準 VRAM，完全不受 WMI 4GB 上限截斷！）
pub fn query_gpus_dxgi() -> Vec<GpuInfo> {
    let mut gpus = Vec::new();
    let mut seen_luids = HashSet::<(u32, u32)>::new();
    unsafe {
        let mut raw_factory: *mut std::ffi::c_void = null_mut();
        let hr = CreateDXGIFactory1(&IID_IDXGIFACTORY1, &mut raw_factory);
        if hr < 0 || raw_factory.is_null() {
            return gpus;
        }
        let factory = raw_factory as *mut IDxgiFactory1;
        let f_vtbl = &*(*factory).vtbl;
        let mut idx: u32 = 0;
        loop {
            let mut raw_adapter: *mut std::ffi::c_void = null_mut();
            let ahr = (f_vtbl.enum_adapters1)(raw_factory, idx, &mut raw_adapter);
            if ahr < 0 || raw_adapter.is_null() {
                break;
            }
            idx += 1;
            let adapter = raw_adapter as *mut IDxgiAdapter1;
            let a_vtbl = &*(*adapter).vtbl;
            let mut desc: DxgiAdapterDesc1 = std::mem::zeroed();
            if (a_vtbl.get_desc1)(raw_adapter, &mut desc) >= 0 {
                let is_sw = (desc.flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0 || desc.vendor_id == 0x1414;
                let luid = (desc.adapter_luid[0], desc.adapter_luid[1]);
                if !is_sw && seen_luids.insert(luid) {
                    let nul = desc
                        .description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.description.len());
                    let name = String::from_utf16_lossy(&desc.description[..nul]).trim().to_string();
                    let dedicated_vram_mb = (desc.dedicated_video_memory as u64) / (1024 * 1024);
                    let shared_mem_mb = (desc.shared_system_memory as u64) / (1024 * 1024);
                    let vendor = match desc.vendor_id {
                        0x10DE => "NVIDIA",
                        0x1002 => "AMD",
                        0x8086 => "Intel",
                        _ => "Other",
                    }
                    .to_string();
                    let is_igpu = classify_gpu_is_igpu(&name, desc.vendor_id, dedicated_vram_mb);
                    gpus.push(GpuInfo {
                        name,
                        vendor,
                        vendor_id: desc.vendor_id,
                        dedicated_vram_mb,
                        shared_mem_mb,
                        is_igpu,
                    });
                }
            }
            (a_vtbl.release)(raw_adapter);
        }
        (f_vtbl.release)(raw_factory);
    }
    // 獨顯排前（依 VRAM 由大到小），內顯排後
    gpus.sort_by(|a, b| {
        a.is_igpu
            .cmp(&b.is_igpu)
            .then_with(|| b.dedicated_vram_mb.cmp(&a.dedicated_vram_mb))
    });
    gpus
}

/// 依硬體規格計算推薦開箱模式（純邏輯函式，方便單元測試涵蓋洋垃圾 / 輕薄本 / 雙卡高配）
pub fn recommend_preset_for_hw(
    total_ram_gb: f64,
    gpus: &[GpuInfo],
) -> (String, String, String) {
    let igpu = gpus.iter().find(|g| g.is_igpu);
    let dgpu = gpus.iter().find(|g| !g.is_igpu);
    let dual = igpu.is_some() && dgpu.is_some();
    let dgpu_vram_gb = dgpu
        .map(|g| (g.dedicated_vram_mb as f64) / 1024.0)
        .unwrap_or(0.0);

    if total_ram_gb < 40.0 {
        (
            "low_ram".to_string(),
            "🪶 低配省記憶體".to_string(),
            format!(
                "偵測到系統記憶體 {:.0} GB，推薦開啟「共享GPU池(5台1GPU)＋低顯存＋背景1F」大幅壓低記憶體與進程數！",
                total_ram_gb
            ),
        )
    } else if dual && total_ram_gb >= 48.0 {
        (
            "dual_gpu".to_string(),
            "⚖️ 雙卡分流（內顯省獨顯）".to_string(),
            format!(
                "偵測到 {:.0} GB 大記憶體＋雙顯卡（{} + {}），推薦將 60% 機台自動導流至內顯吃閒置記憶體，解放獨顯顯存且每台獨享絲滑 10 FPS！",
                total_ram_gb,
                dgpu.map(|g| g.name.as_str()).unwrap_or("獨顯"),
                igpu.map(|g| g.name.as_str()).unwrap_or("內顯"),
            ),
        )
    } else if dgpu.is_some() && dgpu_vram_gb <= 10.5 {
        (
            "junk_single_gpu".to_string(),
            "🧱 洋垃圾單卡多開".to_string(),
            format!(
                "偵測到 {:.0} GB 大記憶體＋無內顯單卡（{} 約 {:.1} GB 顯存），推薦全體開「1.0x 低顯存＋10 FPS＋背景 2F」防止爆顯存黑屏！",
                total_ram_gb,
                dgpu.map(|g| g.name.as_str()).unwrap_or("獨顯"),
                dgpu_vram_gb
            ),
        )
    } else if dgpu.is_some() && dgpu_vram_gb >= 16.0 {
        (
            "high_spec".to_string(),
            "🚀 高配獨顯流暢".to_string(),
            format!(
                "偵測到 {:.0} GB 記憶體＋高顯存獨顯（{} 約 {:.0} GB），顯存充裕可直接全走獨顯享受高畫質流暢體驗！",
                total_ram_gb,
                dgpu.map(|g| g.name.as_str()).unwrap_or("獨顯"),
                dgpu_vram_gb
            ),
        )
    } else {
        (
            "junk_single_gpu".to_string(),
            "🧱 單卡平衡多開".to_string(),
            format!(
                "偵測到 {:.0} GB 大記憶體與單顯卡架構，推薦獨立純淨 Chromium＋全體低顯存 1.0x＋10 FPS 穩順多開！",
                total_ram_gb
            ),
        )
    }
}

/// 毫秒級原生硬體體檢（CPU 執行緒 + 實體記憶體 + DXGI 全顯卡 + 智慧推薦方案）
pub fn detect_hardware_profile() -> HardwareProfile {
    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    let mut ms: MemoryStatusEx = unsafe { std::mem::zeroed() };
    ms.dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
    let (total_ram_gb, avail_ram_gb) = if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        let tot = (ms.ull_total_phys as f64) / (1024.0 * 1024.0 * 1024.0);
        let avl = (ms.ull_avail_phys as f64) / (1024.0 * 1024.0 * 1024.0);
        ((tot * 10.0).round() / 10.0, (avl * 10.0).round() / 10.0)
    } else {
        (16.0, 8.0)
    };
    let gpus = query_gpus_dxgi();
    let igpu = gpus.iter().find(|g| g.is_igpu);
    let dgpu = gpus.iter().find(|g| !g.is_igpu);
    let has_igpu = igpu.is_some();
    let has_dgpu = dgpu.is_some();
    let dual_gpu_ready = has_igpu && has_dgpu;
    let igpu_name = igpu.map(|g| g.name.clone()).unwrap_or_default();
    let dgpu_name = dgpu.map(|g| g.name.clone()).unwrap_or_default();
    let dgpu_vram_mb = dgpu.map(|g| g.dedicated_vram_mb).unwrap_or(0);
    let (recommended_preset, recommend_title, recommend_reason) =
        recommend_preset_for_hw(total_ram_gb, &gpus);

    HardwareProfile {
        cpu_threads,
        total_ram_gb,
        avail_ram_gb,
        gpus,
        has_igpu,
        has_dgpu,
        dual_gpu_ready,
        igpu_name,
        dgpu_name,
        dgpu_vram_mb,
        recommended_preset,
        recommend_title,
        recommend_reason,
    }
}

// ====== 原生 Windows 登錄檔寫入：自動幫新手把 chrome_igpu.exe 設為「省電內顯 (GpuPreference=1;)」======
const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
const KEY_READ_WRITE: u32 = 0x0002_0019 | 0x0002_0006; // KEY_READ | KEY_WRITE
const REG_SZ: u32 = 1;

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(
        hkey: isize,
        lp_sub_key: *const u16,
        reserved: u32,
        lp_class: *const u16,
        dw_options: u32,
        sam_desired: u32,
        lp_security_attributes: *const std::ffi::c_void,
        phk_result: *mut isize,
        lpdw_disposition: *mut u32,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: isize,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hkey: isize,
        lp_value_name: *const u16,
        reserved: u32,
        dw_type: u32,
        lp_data: *const u8,
        cb_data: u32,
    ) -> i32;
    fn RegCloseKey(hkey: isize) -> i32;
}

/// 確保 HKCU\Software\Microsoft\DirectX\UserGpuPreferences 內指定 exe 路徑為 `GpuPreference=1;`（省電 GPU＝內顯）
/// 回傳 Ok(true) 表示本次有新寫入，Ok(false) 表示原本已正確設定無需重寫。
pub fn ensure_igpu_registry_pref(exe_path: &Path) -> Result<bool, String> {
    let subkey = to_wide(r"Software\Microsoft\DirectX\UserGpuPreferences");
    let exe_str = exe_path.to_string_lossy().replace('/', "\\");
    let val_name = to_wide(&exe_str);
    let desired = "GpuPreference=1;";
    let desired_w = to_wide(desired);

    unsafe {
        let mut hkey: isize = 0;
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            null(),
            0,
            KEY_READ_WRITE,
            null(),
            &mut hkey,
            null_mut(),
        );
        if rc != 0 || hkey == 0 {
            return Err(format!("開啟 DirectX 圖形偏好登錄檔失敗 (err={})", rc));
        }

        // 先讀取是否已是 GpuPreference=1;
        let mut reg_type: u32 = 0;
        let mut buf = [0u16; 64];
        let mut cb: u32 = (buf.len() * 2) as u32;
        let qrc = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            null_mut(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut u8,
            &mut cb,
        );
        if qrc == 0 && reg_type == REG_SZ {
            let len_u16 = (cb as usize / 2).min(buf.len());
            let cur = String::from_utf16_lossy(&buf[..len_u16])
                .trim_end_matches('\0')
                .to_string();
            if cur == desired {
                RegCloseKey(hkey);
                return Ok(false);
            }
        }

        let src = RegSetValueExW(
            hkey,
            val_name.as_ptr(),
            0,
            REG_SZ,
            desired_w.as_ptr() as *const u8,
            (desired_w.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if src != 0 {
            return Err(format!("寫入內顯圖形偏好失敗 (err={})", src));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dpapi_roundtrip() {
        let secret = "fufu_super_secret_12345!@#";
        let enc = dpapi_encrypt(secret).expect("dpapi encrypt failed");
        assert!(enc.starts_with("dpapi:"));
        assert_ne!(enc, secret);
        assert_eq!(dpapi_decrypt(&enc), secret);
        // 向下相容舊明文
        assert_eq!(dpapi_decrypt("legacy_plain"), "legacy_plain");
    }

    #[test]
    fn test_propvariant_abi_layout() {
        // Windows x64 COM PROPVARIANT 必須精準 24 bytes，pwsz_val 位於 offset 8
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<PropVariantLpwstr>(), 24);
    }

    #[test]
    fn test_parse_idx_from_title() {
        assert_eq!(parse_idx_from_title("[#003 IP1] Fufu App"), Some(3));
        assert_eq!(parse_idx_from_title("[#025 IP5] Fufu App"), Some(25));
        assert_eq!(parse_idx_from_title("🦊 #003 芙芙工具面板"), None);
        assert_eq!(parse_idx_from_title("🦊 芙芙多開器"), None);
        // 前景活躍偵測應同時認定遊戲窗與對應工具面板
        assert_eq!(parse_active_idx_from_title("[#003 IP1] Fufu App"), Some(3));
        assert_eq!(parse_active_idx_from_title("🦊 #003 芙芙工具面板"), Some(3));
        assert_eq!(parse_active_idx_from_title("🦊 芙芙多開器"), None);
    }

    #[test]
    fn test_dxgi_abi_layout() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<DxgiAdapterDesc1>(), 312);
        assert_eq!(std::mem::size_of::<MemoryStatusEx>(), 64);
    }

    #[test]
    fn test_recommend_preset_profiles() {
        // 1. 雙卡大記憶體工作站（獨顯＋內顯）-> dual_gpu
        let dual_gpus = vec![
            GpuInfo {
                name: "NVIDIA GeForce RTX Desktop GPU".into(),
                vendor: "NVIDIA".into(),
                vendor_id: 0x10DE,
                dedicated_vram_mb: 24564,
                shared_mem_mb: 64000,
                is_igpu: false,
            },
            GpuInfo {
                name: "AMD Radeon(TM) Graphics".into(),
                vendor: "AMD".into(),
                vendor_id: 0x1002,
                dedicated_vram_mb: 2048,
                shared_mem_mb: 64000,
                is_igpu: true,
            },
        ];
        assert_eq!(recommend_preset_for_hw(125.6, &dual_gpus).0, "dual_gpu");

        // 2. 洋垃圾 E5 + 64G + RX 580 8G (無內顯) -> junk_single_gpu
        let junk_gpus = vec![GpuInfo {
            name: "Radeon RX 580 Series".into(),
            vendor: "AMD".into(),
            vendor_id: 0x1002,
            dedicated_vram_mb: 8192,
            shared_mem_mb: 32768,
            is_igpu: false,
        }];
        assert_eq!(recommend_preset_for_hw(64.0, &junk_gpus).0, "junk_single_gpu");
        assert!(!classify_gpu_is_igpu("Radeon RX 580 Series", 0x1002, 8192));

        // 3. 16G/32G 輕薄本 -> low_ram
        assert_eq!(recommend_preset_for_hw(16.0, &dual_gpus).0, "low_ram");
        assert_eq!(recommend_preset_for_hw(32.0, &junk_gpus).0, "low_ram");

        // 4. 單卡 24G 高配無內顯 -> high_spec
        let high_only = vec![dual_gpus[0].clone()];
        assert_eq!(recommend_preset_for_hw(64.0, &high_only).0, "high_spec");
    }

    #[test]
    fn test_detect_hardware_profile_smoke() {
        let hw = detect_hardware_profile();
        assert!(hw.total_ram_gb >= 1.0);
        assert!(hw.cpu_threads >= 1);
        assert!(!hw.gpus.is_empty());
    }
}
