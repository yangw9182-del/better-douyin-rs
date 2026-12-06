//! GPU 进程空闲回收（「Mario 式」内存优化）。
//!
//! ## 背景（全部为实测结论，2026-11）
//! WebView2 的 GPU 进程在播放视频时会向 D3D11 分配器申请一大块显存/内存
//! （实测 1080p 播放时 328MB），**播放结束后只涨不缩**：停播 12s 后仍停在
//! 328MB，因为那是分配器 arena 的高水位，Chromium 没有释放路径。
//!
//! 实测三种回收手段：
//!   - CDP `Memory.simulatePressureNotification`（critical/moderate 各档）
//!     只回收 230→219MB，约 15MB，等于没用；
//!   - `Memory.forciblyPurgeJavaScriptMemory` / `HeapProfiler.collectGarbage`
//!     对 GPU 进程无效（那是 JS 堆）；
//!   - **杀掉 GPU 子进程**：Chromium 会自动重建，实测
//!     关播后 539MB → 298MB（省 241MB），且
//!     ① 应用不崩（`document.title` 正常、DOM 文本长度不变）；
//!     ② 画面逐像素比对差异 **0.0**（截图 mean/sd 完全相同，肉眼无感）；
//!     ③ 重建后立刻播放完全正常（`1920x1080 / rs:4 / err:null / dropped:0`，
//!        实测 fps 119）。
//!
//! 所以这里采用「播放结束后静默一段空闲 → 杀 GPU 进程让它自愈重建」的策略。
//! 只在**确认没有视频/音频在播**时动手，因此不会打断观看，也不会掉画质。
//!
//! ## 为什么不是降画质
//! 另有一组实测：同一条视频切清晰度档位（自动/1080p/720p/540p），
//! GPU 内存 470/460/426/410MB —— 降两档分辨率只省 50MB，说明那 400MB
//! 不是帧缓冲而是解码器/合成器的固定开销。降画质省不到内存，不必让步。
//!
//! 开关：`BD_GPU_RECLAIM=0` 可关掉本机制（默认开启）。

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 播放结束后静置多久才回收。3 秒足够让用户「关掉播放器→再看列表」的动作走完，
/// 又不至于让空闲内存长时间停在高水位。
const IDLE_BEFORE_RECLAIM: Duration = Duration::from_secs(3);
/// 两次回收之间的最小间隔，避免频繁重建 GPU 进程。
const MIN_RECLAIM_INTERVAL: Duration = Duration::from_secs(20);
/// 监视线程的轮询间隔。一次原子读 + 一次比较，开销可忽略。
const TICK: Duration = Duration::from_millis(500);

struct State {
    /// 屏上是否还有已解码的媒体画面（含暂停）。为 true 时绝不回收。
    active: bool,
    /// 自上次回收之后是否播放过。没播过就没什么可回收的，不必杀进程。
    dirty: bool,
    idle_since: Option<Instant>,
    last_reclaim: Option<Instant>,
}

/// GPU 进程空闲回收器。对外只有一个 `set_active`，内部跑一个轻量监视线程。
///
/// 为什么不用事件循环定时器：tao 的 `Event::MainEventsCleared` 配合
/// `ControlFlow::WaitUntil` 在本项目里实测并不可靠 —— 触发过一次之后就再不唤醒，
/// 回收永远等不到。独立线程轮询 500ms 简单且必定生效，代价可以忽略。
pub struct GpuReclaimer {
    state: Arc<Mutex<State>>,
    enabled: Arc<AtomicBool>,
}

impl GpuReclaimer {
    /// 默认**关闭**。
    ///
    /// 这个机制靠 `TerminateProcess` 杀 WebView2 的 GPU 进程来回收约 241MB 私有内存。
    /// `_probe_gl_loop.py` 实测：连续杀 2 次之后，即使新进程命令行是干净的
    /// （没有 `--use-gl=disabled`，因为 `shell.rs` 无条件加了
    /// `--disable-gpu-process-crash-limit`），页面渲染器的 WebGL 通道也会**永久断开**
    /// （`getContext('webgl')` 与 `'webgl2'` 都返回 null），只有重启应用才能恢复。
    ///
    /// 后果对比（1440×1080 播放态，8 逻辑核）：
    ///   - 硬件加速正常：33~54 core%，dropped 0/1180
    ///   - GPU 通道丢失：166~176 core%，dropped 870/9446 (9.2%)，priv 1058~1145MB
    /// 也就是说省下的 241MB 换来的是 CPU 翻 3~5 倍，还要掉帧、还更容易爆内存。
    ///
    /// 所以默认关掉，只留 `BD_GPU_RECLAIM=1` 给「内存极端紧张、宁可卡也要省」的场景。
    pub fn spawn() -> Self {
        let enabled = std::env::var("BD_GPU_RECLAIM")
            .map(|v| v != "0")
            .unwrap_or(false);
        let log = std::env::var("BD_GPU_RECLAIM_LOG")
            .map(|v| v != "0")
            .unwrap_or(false);
        let state = Arc::new(Mutex::new(State {
            active: false,
            dirty: false,
            idle_since: None,
            last_reclaim: None,
        }));

        if enabled {
            let st = state.clone();
            std::thread::Builder::new()
                .name("gpu-reclaim".into())
                .spawn(move || loop {
                    std::thread::sleep(TICK);
                    let mut s = match st.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    if s.active {
                        s.idle_since = None;
                        continue;
                    }
                    if !s.dirty {
                        continue;
                    }
                    let now = Instant::now();
                    let since = *s.idle_since.get_or_insert(now);
                    if now.duration_since(since) < IDLE_BEFORE_RECLAIM {
                        continue;
                    }
                    if let Some(last) = s.last_reclaim {
                        if now.duration_since(last) < MIN_RECLAIM_INTERVAL {
                            continue;
                        }
                    }
                    s.idle_since = None;
                    s.last_reclaim = Some(now);
                    s.dirty = false;
                    drop(s);
                    let ok = kill_gpu_process();
                    if log {
                        eprintln!(
                            "[gpu_reclaim] 静置 {}s，回收 GPU 进程: {}",
                            IDLE_BEFORE_RECLAIM.as_secs(),
                            if ok { "成功" } else { "未找到目标" }
                        );
                    }
                })
                .ok();
        }

        Self {
            state,
            enabled: Arc::new(AtomicBool::new(enabled)),
        }
    }

    /// 前端心跳上报的「画面是否还在」（线程安全，可从事件循环直接调用）。
    ///
    /// 语义是**屏上还有没有已解码的媒体画面**，不是「是否正在播放」：
    /// 暂停的视频画面仍由 GPU 进程持有，此时回收会让画面变黑、视频永久 err=3。
    pub fn set_active(&self, active: bool) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut s) = self.state.lock() {
            s.active = active;
            if active {
                s.dirty = true;
                s.idle_since = None;
            }
        }
    }
}

// ───────────────────────── Win32 ─────────────────────────
#[cfg(target_os = "windows")]
mod win {
    use std::ffi::c_void;

    pub type HANDLE = isize;

    pub const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    pub const PROCESS_TERMINATE: u32 = 0x0001;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    /// 读目标进程内的命令行字符串需要它；只给 QUERY_LIMITED_INFORMATION 时
    /// ReadProcessMemory 会失败（实测表现为「回收 GPU 进程: 未找到目标」）。
    pub const PROCESS_VM_READ: u32 = 0x0010;
    pub const INVALID_HANDLE_VALUE: isize = -1;
    pub const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;

    #[repr(C)]
    #[derive(Clone)]
    pub struct PROCESSENTRY32W {
        pub dwSize: u32,
        pub cntUsage: u32,
        pub th32ProcessID: u32,
        pub th32DefaultHeapID: usize,
        pub th32ModuleID: u32,
        pub cntThreads: u32,
        pub th32ParentProcessID: u32,
        pub pcPriClassBase: i32,
        pub dwFlags: u32,
        pub szExeFile: [u16; 260],
    }

    #[repr(C)]
    pub struct UNICODE_STRING {
        pub Length: u16,
        pub MaximumLength: u16,
        pub Buffer: *const u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
        pub fn Process32FirstW(snap: HANDLE, entry: *mut PROCESSENTRY32W) -> i32;
        pub fn Process32NextW(snap: HANDLE, entry: *mut PROCESSENTRY32W) -> i32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> HANDLE;
        pub fn CloseHandle(handle: HANDLE) -> i32;
        pub fn TerminateProcess(handle: HANDLE, code: u32) -> i32;
        pub fn GetCurrentProcessId() -> u32;
        pub fn ReadProcessMemory(
            handle: HANDLE,
            base: *const c_void,
            buf: *mut c_void,
            size: usize,
            read: *mut usize,
        ) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        pub fn NtQueryInformationProcess(
            handle: HANDLE,
            class: u32,
            info: *mut c_void,
            len: u32,
            ret: *mut u32,
        ) -> i32;
    }
}

/// 读取目标进程的命令行（不存在/无权限时返回空串）。
///
/// 关键点：`NtQueryInformationProcess(ProcessCommandLineInformation=60)` 只要求
/// `PROCESS_QUERY_LIMITED_INFORMATION`，而且它把命令行**整段复制进调用方给的缓冲区**，
/// 返回的 `UNICODE_STRING.Buffer` 指向的是**自己的**缓冲区（实测 inside=True），
/// 不能拿它当目标进程地址去 ReadProcessMemory（那会失败，错误码 299/5）。
/// 早期版本就是这么写的，表现为「回收 GPU 进程: 未找到目标」。
#[cfg(target_os = "windows")]
fn process_cmdline(pid: u32) -> String {
    use std::ffi::c_void;
    use win::*;

    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h == 0 || h == INVALID_HANDLE_VALUE {
            return String::new();
        }
        // 缓冲区要大一些：WebView2 子进程的命令行实测可达 2100+ 字节。
        let mut buf = vec![0u8; 32768];
        let base = buf.as_ptr() as usize;
        let mut ret: u32 = 0;
        let st = NtQueryInformationProcess(
            h,
            PROCESS_COMMAND_LINE_INFORMATION,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut ret,
        );
        CloseHandle(h);
        if st != 0 {
            return String::new();
        }
        let us = &*(buf.as_ptr() as *const UNICODE_STRING);
        // 防御：Buffer 必须落在我们自己的缓冲区里，否则不去解引用。
        let p = us.Buffer as usize;
        if us.Length == 0 || p < base || p >= base + buf.len() {
            return String::new();
        }
        let off = p - base;
        let n = (us.Length / 2) as usize;
        let wide: Vec<u16> = buf[off..off + n * 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&wide)
    }
}

#[cfg(not(target_os = "windows"))]
fn process_cmdline(_pid: u32) -> String {
    String::new()
}

/// 找到本进程树下、命令行含 `--type=gpu-process` 的 WebView2 子进程并杀掉。
///
/// WebView2 的进程是三代结构：本 exe → msedgewebview2.exe(browser) →
/// {gpu-process, renderer, utility…}，所以要按父子关系递归找，不能只看直接子进程。
#[cfg(target_os = "windows")]
fn kill_gpu_process() -> bool {
    use std::ffi::c_void;
    use win::*;

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap == 0 {
        return false;
    }
    let mut entries: Vec<(u32, u32, String)> = Vec::new();
    let mut e = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        cntUsage: 0,
        th32ProcessID: 0,
        th32DefaultHeapID: 0,
        th32ModuleID: 0,
        cntThreads: 0,
        th32ParentProcessID: 0,
        pcPriClassBase: 0,
        dwFlags: 0,
        szExeFile: [0; 260],
    };
    unsafe {
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                let end = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
                entries.push((
                    e.th32ProcessID,
                    e.th32ParentProcessID,
                    String::from_utf16_lossy(&e.szExeFile[..end]),
                ));
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }

    // 从自己出发做 BFS，收集所有后代 pid。
    let me = unsafe { GetCurrentProcessId() };
    let mut frontier = vec![me];
    let mut descendants: Vec<u32> = Vec::new();
    while let Some(p) = frontier.pop() {
        for (pid, ppid, _name) in &entries {
            if *ppid == p && !descendants.contains(pid) {
                descendants.push(*pid);
                frontier.push(*pid);
            }
        }
    }

    let mut target: Option<u32> = None;
    let dbg = std::env::var("BD_GPU_RECLAIM_LOG").map(|v| v != "0").unwrap_or(false);
    for pid in &descendants {
        let cmd = process_cmdline(*pid);
        if dbg {
            eprintln!(
                "[gpu_reclaim] 候选 pid={} cmdlen={} head={}",
                pid,
                cmd.len(),
                cmd.chars().take(60).collect::<String>()
            );
        }
        if cmd.is_empty() {
            continue;
        }
        let lower = cmd.to_ascii_lowercase();
        if lower.contains("--type=gpu-process") && !lower.contains("--dry-run") {
            target = Some(*pid);
            break;
        }
    }
    let Some(pid) = target else { return false };

    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h == 0 || h == INVALID_HANDLE_VALUE {
            return false;
        }
        let ok = TerminateProcess(h, 1);
        CloseHandle(h);
        let _ = std::mem::size_of::<c_void>();
        ok != 0
    }
}

#[cfg(not(target_os = "windows"))]
fn kill_gpu_process() -> bool {
    false
}
