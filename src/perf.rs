//! 应用内性能分析数据源：本应用进程树 CPU / 私有内存 / GPU 引擎占用。
//!
//! ## 为什么走 PowerShell 子进程而不是 Win32 FFI
//! `Cargo.toml` 里没有 `windows` crate，为这一个功能加依赖会拖进一次大体积
//! 下载 + 编译；而 `_kernels/memcpu.ps1` 已经把口径全部验证过：
//!   - **递归本应用进程树**（`better-douyin-rs` 的所有后代，WebView2 的
//!     gpu-process / renderer / utility / crashpad 都在里面）；
//!   - 按命令行 `--type=gpu-process|renderer|utility` 分角色；
//!   - **私有内存用 `PrivateMemorySize64`**（不用工作集 ws，ws 会把共享的
//!     GPU/DLL 内存算进来，比真实占用高 2~3 倍）；
//!   - CPU 用两次 `Get-Process.CPU` 差分除以秒数；
//!   - GPU 计数器 `\GPU Engine(*)\Utilization Percentage` 按 `engtype` 聚合，
//!     **键名是小写的 `videodecode`**（大写取不到，踩过）。
//!
//! ## 为什么是后台线程 + 内存缓存
//! 进程树枚举 + 计数器查询本身要 1~2 秒。如果前端 1s 轮询时现跑脚本，
//! 采样本身就把 CPU 顶起来了（设计文档硬约束 4）。所以这里跑一个后台采样
//! 线程，每 `SAMPLE_INTERVAL` 采一次，结果放内存；`/api/perf` 只读缓存。
//! 前端拿到 `ageMs` 就能知道数据新不新鲜。
//!
//! ## 按需采样（`IDLE_STOP_MS`）
//! 采样线程**不是常驻跑**：只有最近 `IDLE_STOP_MS` 内有人请求过 `/api/perf`
//! （HUD 或设置页「性能」Tab 开着）才起 powershell。理由是实测那个 powershell
//! 子进程常驻时私有内存 71.5~87.2MB、30 秒窗口 61% 的时间存在，而它是本进程
//! 的直接子进程，会被算进「应用内存」——被测工具自己污染被测数据。
//!
//! 开关：`BD_PERF=0` 可关掉采样线程。

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{routing::get, Json, Router};
use serde_json::{json, Value};

use crate::api::SharedState;

/// 两次采样之间的间隔。脚本内部本身要占约 1s（CPU 差分窗口）+ 一次
/// GPU 计数器查询，所以后台大约 1/4 时间有一个 powershell 进程在跑，
/// 实测总开销 <1% CPU（见设计文档「不影响被测对象」目标）。
const SAMPLE_INTERVAL: Duration = Duration::from_secs(4);

/// 空闲多久就停止采样（毫秒）。
///
/// 采样走 `powershell` 子进程，实测它**常驻时私有内存 71.5~87.2MB、
/// 30 秒窗口里 61% 的时间存在**，而且它是本进程的直接子进程，会被
/// 算进「应用内存」——等于让被测工具自己污染被测数据（`/api/perf`
/// 自报的 priv 比真实值高约 12%）。
///
/// 所以改成**按需采样**：只有最近 `IDLE_STOP_MS` 内有人请求过
/// `/api/perf`（HUD 或设置页「性能」Tab 打开着）才起 powershell；
/// 关掉面板后立刻停手，省掉那 72MB 与约 2 core% 的常驻开销。
const IDLE_STOP_MS: i64 = 20_000;

/// 空闲时轮询「有没有人来看数据」的间隔。
const IDLE_POLL: Duration = Duration::from_millis(500);

/// 最近一次 `/api/perf` 请求的时间戳（毫秒）。0 表示启动以来没人请求过。
static LAST_HIT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// CPU 差分窗口（秒）。太短会让单核抖动被放大，1s 与 `memcpu.ps1` 一致。
/// （实际值写在脚本里，这里只作文档说明。）

struct Snapshot {
    data: Value,
    at_ms: i64,
}

static SNAPSHOT: OnceLock<Arc<Mutex<Snapshot>>> = OnceLock::new();

/// 现场补采的「单飞」闸门。
///
/// ★ 2026-12-11 实测：HUD 冷启时页面会同时发 4 个 `/api/perf`（`Co()` 首屏 +
/// 4s 轮询 + 设置页性能 Tab 各自一份），原来每个请求都各自 `spawn_blocking`
/// 跑一次 powershell —— 实测 7 个 powershell 进程抢 CPU、每个都要 **14.9s**
/// 才返回，串行只需 7.5s。加闸门后只有第一个真跑，其余排队复用它的结果。
static SAMPLE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

pub fn routes() -> Router<SharedState> {
    Router::new().route("/api/perf", get(perf_handler))
}

/// 启动后台采样线程（幂等）。由 `main.rs` 在窗口创建前调用一次。
pub fn start() {
    if SNAPSHOT.get().is_some() {
        return;
    }
    let enabled = std::env::var("BD_PERF").map(|v| v != "0").unwrap_or(true);
    if !enabled {
        tracing::info!("perf sampler disabled by BD_PERF=0");
        return;
    }

    let cell = Arc::new(Mutex::new(Snapshot {
        data: json!({ "ok": false, "pending": true }),
        at_ms: 0,
    }));
    if SNAPSHOT.set(cell.clone()).is_err() {
        return;
    }

    let script = std::env::temp_dir().join("better-douyin-perf.ps1");
    if let Err(err) = std::fs::write(&script, PERF_SCRIPT) {
        tracing::warn!("perf script write failed: {err}");
        return;
    }

    let spawned = std::thread::Builder::new()
        .name("perf-sampler".to_string())
        .spawn(move || {
            loop {
                // 没人看数据就不采样：powershell 子进程常驻要 72MB，
                // 而且它自己也算在本应用的进程树里，会把内存读数抬高。
                let idle = is_idle();
                if idle {
                    if let Ok(mut guard) = cell.lock() {
                        if guard.data.get("ok").and_then(Value::as_bool) != Some(false) {
                            guard.data = json!({ "ok": false, "idle": true });
                            guard.at_ms = 0;
                        }
                    }
                    std::thread::sleep(IDLE_POLL);
                    continue;
                }
                let data = run_sample(&script);
                let at_ms = now_ms();
                if let Ok(mut guard) = cell.lock() {
                    guard.data = data;
                    guard.at_ms = at_ms;
                }
                std::thread::sleep(SAMPLE_INTERVAL);
            }
        });
    if let Err(err) = spawned {
        tracing::warn!("perf sampler spawn failed: {err}");
    }
}

/// 最近 `IDLE_STOP_MS` 内没人请求过 `/api/perf` 就认为空闲。
fn is_idle() -> bool {
    let last = LAST_HIT_MS.load(Ordering::Relaxed);
    last == 0 || now_ms() - last > IDLE_STOP_MS
}

/// 记录一次数据读取，唤醒采样线程继续工作。
fn touch() {
    LAST_HIT_MS.store(now_ms(), Ordering::Relaxed);
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn run_sample(script: &std::path::Path) -> Value {
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ])
    .arg(script);
    // ★ 必须加 CREATE_NO_WINDOW：不加的话每次采样都会在桌面上闪一个黑色控制台
    // 窗口（实测每 4s 一次，窗口标题是 powershell.exe）。HUD/设置页开着时用户
    // 会一直看到闪屏。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output();

    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                let err = String::from_utf8_lossy(&out.stderr);
                return json!({
                    "ok": false,
                    "error": "empty output",
                    "stderr": err.chars().take(300).collect::<String>(),
                });
            }
            match serde_json::from_str::<Value>(&text) {
                Ok(value) => value,
                Err(err) => json!({
                    "ok": false,
                    "error": format!("parse: {err}"),
                    "raw": text.chars().take(300).collect::<String>(),
                }),
            }
        }
        Err(err) => json!({ "ok": false, "error": format!("spawn: {err}") }),
    }
}

/// 缓存是否「没有可用数据」（空闲态的 `{"ok":false,"idle":true}` 也算）。
fn is_stale(cell: &Arc<Mutex<Snapshot>>) -> Result<bool, ()> {
    let guard = cell.lock().map_err(|_| ())?;
    Ok(guard.at_ms == 0
        || guard.data.get("ok").and_then(Value::as_bool) != Some(true)
        || guard.data.get("total").is_none())
}

async fn perf_handler() -> Json<Value> {
    // 有人来读数据 → 唤醒采样线程（见 IDLE_STOP_MS 注释）。
    touch();
    let Some(cell) = SNAPSHOT.get() else {
        return Json(json!({
            "ok": false,
            "error": "perf sampler not started",
            "hint": "BD_PERF=0 关掉了采样，或启动阶段写脚本失败",
        }));
    };

    // 空闲期间线程停手，缓存里要么是 `{"idle":true}` 要么是 `{"pending":true}`。
    // 以前这里直接返回它 → 用户刚打开 HUD 的第一屏永远是空的（`ageMs:-1`），
    // 看起来像「统计不到内核进程」。现在改成现场补采一次：脚本本身约 1~2s，
    // 用 spawn_blocking 避免堵住 axum 的 async worker。
    let stale = match is_stale(cell) {
        Ok(v) => v,
        Err(_) => {
            return Json(json!({ "ok": false, "error": "perf snapshot lock poisoned" }));
        }
    };
    if stale {
        // 单飞：并发请求里只有一个真正起 powershell，其余拿到锁后因为缓存已经
        // 变新鲜而直接复用（见 `SAMPLE_LOCK` 注释里的实测数据）。
        let lock = SAMPLE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
        let _guard = lock.lock().await;
        if is_stale(cell).unwrap_or(false) {
            let script = std::env::temp_dir().join("better-douyin-perf.ps1");
            if script.exists() {
                if let Ok(data) = tokio::task::spawn_blocking(move || run_sample(&script)).await {
                    let at_ms = now_ms();
                    if let Ok(mut guard) = cell.lock() {
                        guard.data = data;
                        guard.at_ms = at_ms;
                    }
                }
            }
        }
    }

    let (data, at_ms) = match cell.lock() {
        Ok(guard) => (guard.data.clone(), guard.at_ms),
        Err(_) => (
            json!({ "ok": false, "error": "perf snapshot lock poisoned" }),
            0,
        ),
    };
    let age_ms = if at_ms > 0 { now_ms() - at_ms } else { -1 };
    Json(json!({
        "ok": true,
        "sampledAt": at_ms,
        "ageMs": age_ms,
        "sample": data,
    }))
}

/// 采样脚本。与 `_kernels/memcpu.ps1` 同口径，额外输出每个角色的内存与
/// 进程明细，并把 CPU 差分窗口固定为 1s。
const PERF_SCRIPT: &str = r##"
$ErrorActionPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$WINDOW = 1

$exe = Get-Process better-douyin-rs -ErrorAction SilentlyContinue
if (-not $exe) { Write-Output '{"ok":false,"error":"no-app"}'; exit 0 }

$roots = @($exe | Select-Object -ExpandProperty Id)
# 只收本应用自己的进程：exe 白名单 + 创建时间不早于根进程。
# 踩过坑：Magpie 缩放工具（magpie-windows-amd64.exe）和它拉起的 msedgewebview2 曾被纯
# ParentProcessId 递归收进来，凭空多 ~235MB / 3 个进程；孤儿进程的 ParentProcessId 会指回
# 本树，必须用创建时间挡住早于根进程的进程。
$rootStart = ($exe | Measure-Object -Property StartTime -Minimum).Minimum
$allow = '^(better-douyin-rs|msedgewebview2|conhost)\.exe$'
$skipForeign = 0
$all = @(Get-CimInstance Win32_Process)
$tree = New-Object System.Collections.Generic.HashSet[int]
foreach ($r in $roots) { [void]$tree.Add([int]$r) }
$changed = $true
while ($changed) {
    $changed = $false
    foreach ($p in $all) {
        if (-not $tree.Contains([int]$p.ParentProcessId)) { continue }
        if ($tree.Contains([int]$p.ProcessId)) { continue }
        if ([string]$p.Name -notmatch $allow) { $skipForeign++; continue }
        if ($p.CreationDate -lt $rootStart) { $skipForeign++; continue }
        [void]$tree.Add([int]$p.ProcessId)
        $changed = $true
    }
}

$cmd = @{}
foreach ($p in $all) {
    if ($tree.Contains([int]$p.ProcessId)) { $cmd[[int]$p.ProcessId] = [string]$p.CommandLine }
}

$prev = @{}
foreach ($id in $tree) {
    $pp = Get-Process -Id $id -ErrorAction SilentlyContinue
    if ($pp) { $prev[$id] = $pp.CPU }
}

Start-Sleep -Seconds $WINDOW

$list = @()
$tot = 0.0
$privTot = 0.0
$roleCpu = @{ main = 0.0; gpu = 0.0; rnd = 0.0; util = 0.0; crash = 0.0 }
$rolePriv = @{ main = 0.0; gpu = 0.0; rnd = 0.0; util = 0.0; crash = 0.0 }

foreach ($id in $tree) {
    $pp = Get-Process -Id $id -ErrorAction SilentlyContinue
    if (-not $pp) { continue }
    $role = 'main'
    $cl = [string]$cmd[$id]
    if ($cl -match '--type=gpu-process') { $role = 'gpu' }
    elseif ($cl -match '--type=renderer') { $role = 'rnd' }
    elseif ($cl -match '--type=utility') { $role = 'util' }
    elseif ($cl -match 'crashpad') { $role = 'crash' }
    $d = 0.0
    if ($null -ne $prev[$id]) { $d = $pp.CPU - $prev[$id] }
    $pct = [math]::Round(($d / $WINDOW) * 100, 1)
    $priv = [math]::Round($pp.PrivateMemorySize64 / 1MB, 1)
    $tot += $pct
    $privTot += $priv
    if ($roleCpu.ContainsKey($role)) {
        $roleCpu[$role] = $roleCpu[$role] + $pct
        $rolePriv[$role] = $rolePriv[$role] + $priv
    }
    $list += [pscustomobject]@{ pid = [int]$id; role = $role; cpu = $pct; privMB = $priv }
}

$engines = @{}
$pat = 'pid_(' + ($tree -join '|') + ')_'
$sn = (Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction SilentlyContinue).CounterSamples
foreach ($s in $sn) {
    if ($s.CookedValue -le 0) { continue }
    if ($s.InstanceName -notmatch $pat) { continue }
    $t = 'other'
    if ($s.InstanceName -match 'engtype_(\w+)') { $t = $matches[1] }
    if ($engines.ContainsKey($t)) { $engines[$t] = [math]::Round($engines[$t] + $s.CookedValue, 2) }
    else { $engines[$t] = [math]::Round($s.CookedValue, 2) }
}

$roles = @{}
foreach ($k in @('main','gpu','rnd','util','crash')) {
    $roles[$k] = [pscustomobject]@{ cpu = [math]::Round($roleCpu[$k], 1); privMB = [math]::Round($rolePriv[$k], 1) }
}

$out = [pscustomobject]@{
    ok = $true
    procs = $tree.Count
    skipped = $skipForeign
    windowSec = $WINDOW
    total = [pscustomobject]@{ cpu = [math]::Round($tot, 1); privMB = [math]::Round($privTot, 1) }
    roles = $roles
    engines = $engines
    list = $list
}
$out | ConvertTo-Json -Compress -Depth 6
"##;
