//! 单实例保护。
//!
//! 为什么必须有：本应用的运行成本不是一点 CPU，而是一整棵 WebView2 进程树
//! （实测空闲 366MB working set / 147MB private，7~8 个进程）。用户双击两次
//! 图标就会真起两份 —— 两套 GPU 进程、两套 renderer、两个 `--login` 常驻窗，
//! 内存直接翻倍，还会互相抢音频设备（外放两份声音）。
//!
//! 以前完全没有这层保护：`grep CreateMutex|single_instance|FindWindow` 在
//! `src/` 下 0 命中。端口冲突只能挡住「同一个 PORT」，而第二份实例如果
//! PORT 不同（环境变量/配置差异）就完全不受限。
//!
//! 实现用命名互斥体（`CreateMutexW`）：跨进程、进程崩了由内核自动释放，
//! 不需要 PID 文件那种「崩溃后留下假锁」的清理逻辑。
//!
//! 一个必要的细节：`shell::restart_self` 会**在旧实例还活着的时候**拉起新实例
//! （旧实例要先走完 tao 的退出流程才会真正退出），所以这里不能「拿不到就立刻
//! 退出」，而要在有限时间内重试等旧实例放手。

/// 拿到就代表「我是唯一实例」；进程存活期间必须一直持有，drop 时释放。
pub struct InstanceGuard {
    #[cfg(target_os = "windows")]
    handle: *mut core::ffi::c_void,
}

// 句柄本身是进程内的内核对象引用，跨线程传递没有额外风险。
unsafe impl Send for InstanceGuard {}
unsafe impl Sync for InstanceGuard {}

#[cfg(target_os = "windows")]
mod win {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attrs: *const c_void, owner: i32, name: *const u16) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    const ERROR_ALREADY_EXISTS: u32 = 183;

    /// 返回 `Ok(handle)` 表示本次调用真的创建了新互斥体；
    /// `Ok(null)` 表示内核调用失败（此时放行启动，不能因为拿不到锁就用不了）；
    /// `Err(())` 表示已经有别的实例持有它。
    pub fn create(name: &str) -> Result<*mut c_void, ()> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(core::ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            eprintln!("[single_instance] CreateMutexW 失败，跳过单实例检查");
            return Ok(core::ptr::null_mut());
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe { CloseHandle(handle) };
            return Err(());
        }
        Ok(handle)
    }

    pub fn close(handle: *mut c_void) {
        if !handle.is_null() {
            unsafe { CloseHandle(handle) };
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    use core::ffi::c_void;
    pub fn create(_name: &str) -> Result<*mut c_void, ()> {
        Ok(core::ptr::null_mut())
    }
    pub fn close(_handle: *mut c_void) {}
}

/// 互斥体名。`Local\` 前缀表示「当前登录会话内唯一」—— 这正好对上需求：
/// 同一台机器不同用户各开一份互不干扰，同一用户重复启动才要挡住。
const MUTEX_NAME: &str = "Local\\better-douyin-rs-single-instance";

/// 尝试成为唯一实例。
///
/// `wait_ms` 之内反复重试（`shell::restart_self` 拉起的实例需要等旧实例放手）。
/// 返回 `None` 表示已有实例在跑，调用方应当直接退出。
pub fn acquire(wait_ms: u64) -> Option<InstanceGuard> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    let mut warned = false;
    loop {
        match win::create(MUTEX_NAME) {
            Ok(handle) => {
                #[cfg(target_os = "windows")]
                return Some(InstanceGuard { handle });
                #[cfg(not(target_os = "windows"))]
                return Some(InstanceGuard {});
            }
            Err(()) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                if !warned {
                    eprintln!("[single_instance] 已有实例在运行，等待其退出…");
                    warned = true;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        win::close(self.handle);
    }
}
