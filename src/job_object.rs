//! Windows Job Object：让子进程树跟着宿主一起死。
//!
//! 背景（m290xx）：登录窗 / 动作代理窗 / 验证窗都是本程序 `--login` 起的子进程，
//! 它们自己又会拉起一整套 `msedgewebview2.exe`（浏览器进程 + 渲染 + GPU + 音频）。
//! 平时靠 `shutdown_children()` 在退出路径上 `kill()` 子进程，但那条路有个致命前提：
//! **宿主进程得有机会执行到那段代码**。如果是被任务管理器强杀、被 `panic=abort` 带走、
//! 或者干脆蓝屏/断电，`kill()` 根本没跑 —— 子进程和它的 WebView2 树会变成孤儿继续
//! 活着，其中音频子进程还在出声。用户看到的就是「我都关了，怎么还有声音」。
//!
//! 正解是交给内核：把每个子进程 `AssignProcessToJobObject` 进一个带
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 job。这个 job 的句柄只存在于宿主进程里，
//! 宿主无论是正常退出还是被强杀，内核都会关闭所有句柄；最后一个句柄消失时内核
//! **无条件终止 job 内全部进程**。这条路不依赖我们自己的任何清理代码。
//!
//! 为什么只 assign 子进程、不 assign 自己：某些启动器（任务计划程序、部分 IDE、
//! Sandboxie 之类）会把本程序塞进它自己的 job 里，而 Windows 8 之前不允许嵌套、
//! Windows 8+ 也要求外层 job 显式开启嵌套。把自己 assign 进去会很脆。子进程是我们
//! 自己 `Command::spawn` 出来的，干净。
//!
//! 时序注意：`AssignProcessToJobObject` 只对**之后**创建的后代生效 —— 已经在 job 外
//! 出生的孙进程不会自动加入。所以必须在 spawn 返回后**立刻** assign，抢在子进程
//! 拉起 WebView2 之前。子进程要跑完 Rust 运行时初始化、解析参数、建窗口才去拉
//! WebView2，这个窗口是几十毫秒级，足够；万一还是晚了，`shutdown_children()`
//! 兜住正常退出那条路。

#[cfg(target_os = "windows")]
mod imp {
    use std::io;
    use std::process::{Child, Command};
    use std::sync::atomic::{AtomicIsize, Ordering};

    type Handle = *mut core::ffi::c_void;

    /// 宿主持有的 job 句柄。存成 `isize` 而不是指针，因为 `AtomicPtr` 只接受 `*mut T`
    /// 且我们要在 static 里放它；0 表示还没建。
    static JOB: AtomicIsize = AtomicIsize::new(0);

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    /// `JobObjectExtendedLimitInformation`
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;

    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 在 x64 上是 144 字节：
    /// `JOBOBJECT_BASIC_LIMIT_INFORMATION`(64) + `IO_COUNTERS`(48) + 4×`SIZE_T`(32)。
    /// 不手写整个结构体 —— 字段一多、对齐一错就是内存越界，而且编译器不会报。
    /// 用一块 8 字节对齐的裸 buffer，只往 `LimitFlags` 的已知偏移（16）里写。
    #[repr(C, align(8))]
    #[derive(Clone, Copy)]
    struct ExtLimitInfo {
        raw: [u8; 144],
    }

    impl ExtLimitInfo {
        const fn zeroed() -> Self {
            Self { raw: [0u8; 144] }
        }

        fn set_limit_flags(&mut self, flags: u32) {
            // BasicLimitInformation 的前两个字段是各 8 字节的 LARGE_INTEGER，
            // 所以 LimitFlags 落在 offset 16。
            const OFF: usize = 16;
            self.raw[OFF..OFF + 4].copy_from_slice(&flags.to_le_bytes());
        }
    }

    /// `PROCESSENTRY32W`（x64）：dwSize(u32) + cntUsage(u32) + th32ProcessID(u32)
    /// + th32DefaultHeapID(usize) + th32ModuleID(u32) + cntThreads(u32)
    /// + th32ParentProcessID(u32) + pcPriClassBase(i32) + dwFlags(u32)
    /// + szExeFile([u16;260])。共 568 字节，8 字节对齐。
    /// 同样不手写全字段，用裸 buffer 只读需要的两个偏移，避免对齐错位。
    #[repr(C, align(8))]
    struct ProcEntry {
        raw: [u8; 568],
    }

    impl ProcEntry {
        const fn zeroed() -> Self {
            Self { raw: [0u8; 568] }
        }
        fn pid(&self) -> u32 {
            u32::from_le_bytes(self.raw[8..12].try_into().unwrap())
        }
        fn parent(&self) -> u32 {
            // 偏移：8(dwSize) + 4(cntUsage) + 4(pid) + 8(heapID) + 4(moduleID)
            // + 4(cntThreads) = 32；th32ParentProcessID 在 32。
            u32::from_le_bytes(self.raw[32..36].try_into().unwrap())
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *mut core::ffi::c_void, name: *const u16) -> Handle;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcEntry) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcEntry) -> i32;
        fn SetInformationJobObject(
            job: Handle,
            class: u32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// 懒建 job 并返回句柄；建不出来就返回空（调用方退回旧逻辑，不影响功能）。
    fn ensure_job() -> Handle {
        let cached = JOB.load(Ordering::Acquire);
        if cached != 0 {
            return cached as Handle;
        }
        unsafe {
            let job = CreateJobObjectW(core::ptr::null_mut(), core::ptr::null());
            if job.is_null() {
                eprintln!("[job] CreateJobObjectW 失败：{}", io::Error::last_os_error());
                return core::ptr::null_mut();
            }
            let mut info = ExtLimitInfo::zeroed();
            info.set_limit_flags(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const ExtLimitInfo as *const core::ffi::c_void,
                std::mem::size_of::<ExtLimitInfo>() as u32,
            );
            if ok == 0 {
                eprintln!(
                    "[job] SetInformationJobObject 失败：{}（子进程不会被内核托管）",
                    io::Error::last_os_error()
                );
                let _ = CloseHandle(job);
                return core::ptr::null_mut();
            }
            // 故意不 close：句柄活到进程结束，内核在最后一句柄消失时动手。
            // CAS 防止并发调用各建一个（多建本身无害，但会多留一个句柄）。
            match JOB.compare_exchange(0, job as isize, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => job,
                Err(existing) => {
                    let _ = CloseHandle(job);
                    existing as Handle
                }
            }
        }
    }

    /// 把一个已存在进程拉进 job。失败只打日志：这是兜底机制，不是功能依赖。
    pub fn assign_process(pid: u32) -> bool {
        let job = ensure_job();
        if job.is_null() {
            return false;
        }
        unsafe {
            let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc.is_null() {
                eprintln!(
                    "[job] OpenProcess({pid}) 失败：{}",
                    io::Error::last_os_error()
                );
                return false;
            }
            let ok = AssignProcessToJobObject(job, proc);
            let err = io::Error::last_os_error();
            let _ = CloseHandle(proc);
            if ok == 0 {
                // ERROR_ACCESS_DENIED(5) 通常是「进程已经是某个 job 的成员且外层没开嵌套」，
                // 对我们生成的子进程基本不会发生；真发生了也是退回 shutdown_children 兜底。
                eprintln!("[job] AssignProcessToJobObject({pid}) 失败：{err}");
                return false;
            }
            true
        }
    }

    /// `Command::spawn` + 立刻把子进程纳入 job。
    ///
    /// 替代裸 `spawn()`：调用点只需要把 `cmd.spawn()` 换成 `spawn_tracked(&mut cmd)`，
    /// 拿到的 `io::Result<Child>` 语义完全一致。
    pub fn spawn_tracked(cmd: &mut Command) -> io::Result<Child> {
        let child = cmd.spawn()?;
        if !assign_process(child.id()) {
            eprintln!("[job] 子进程 {} 未能纳入 job，仅靠 shutdown_children 兜底", child.id());
        }
        Ok(child)
    }

    /// 把**本进程的所有直接子进程**纳入 job，返回成功纳入的数量。
    ///
    /// 为什么需要这个：主窗口自己的 WebView2 浏览器进程（`msedgewebview2.exe
    /// --type=browser`）是宿主的直接子进程，但它不是我们 `Command::spawn` 出来的，
    /// `spawn_tracked` 管不到它。于是出现过一个很坑的故障链（2026-12-02 实测）：
    /// 宿主被强杀 → WebView2 树全部变成孤儿 → 孤儿浏览器进程继续持有
    /// `webview2_data/EBWebView` 的配置目录锁和调试端口 → 新宿主建不出 view，
    /// `builder.build()` 卡住/静默失败 → `ui_ready` 永不到达 → 窗口永远不显示，
    /// 用户看到的就是「双击没反应 / 无响应」。
    ///
    /// 把子进程收进带 `KILL_ON_JOB_CLOSE` 的 job 之后，宿主无论怎么死，内核都会
    /// 连 WebView2 树一起收掉，孤儿从设计上不再可能出现。
    ///
    /// 纳入 job 的后代会自动继承 job 成员身份，所以只需要接管这一层直接子进程。
    /// 失败一律只打日志：这是纵深防御，不是功能依赖。
    pub fn adopt_children() -> usize {
        let job = ensure_job();
        if job.is_null() {
            return 0;
        }
        let me = std::process::id();
        let mut adopted = 0usize;
        let mut seen = 0usize;
        for pid in direct_children(me) {
            seen += 1;
            if assign_process(pid) {
                adopted += 1;
            }
        }
        if seen > 0 && adopted != seen {
            eprintln!("[job] adopt_children: 发现 {seen} 个直接子进程，成功纳入 {adopted} 个");
        }
        adopted
    }

    /// 用 Toolhelp 快照列出 `parent` 的直接子进程。
    ///
    /// 这里刻意不读命令行：只需要父子关系就能认出 WebView2 浏览器进程，
    /// 而读命令行要碰 PEB（跨进程读内存），脆且没必要。
    fn direct_children(parent: u32) -> Vec<u32> {
        const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
        const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE || snap.is_null() {
                return Vec::new();
            }
            let mut out = Vec::new();
            let mut entry = ProcEntry::zeroed();
            // dwSize 必须由调用方填好，否则 Process32FirstW 直接失败。
            entry.raw[0..4].copy_from_slice(&(568u32).to_le_bytes());
            let mut ok = Process32FirstW(snap, &mut entry);
            while ok != 0 {
                if entry.parent() == parent && entry.pid() != 0 {
                    out.push(entry.pid());
                }
                entry.raw[0..4].copy_from_slice(&(568u32).to_le_bytes());
                ok = Process32NextW(snap, &mut entry);
            }
            let _ = CloseHandle(snap);
            out
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use std::io;
    use std::process::{Child, Command};

    pub fn assign_process(_pid: u32) -> bool {
        false
    }

    pub fn spawn_tracked(cmd: &mut Command) -> io::Result<Child> {
        cmd.spawn()
    }

    pub fn adopt_children() -> usize {
        0
    }
}

pub use imp::{adopt_children, assign_process, spawn_tracked};
