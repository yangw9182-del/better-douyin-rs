//! WebView2 桌面外壳：tao 窗口 + wry WebView，替代 Python 版的 pywebview。
//!
//! 前端（Python 版构建产物）通过 `window.pywebview.api.{minimize,toggle_maximize,close,open_external_url}`
//! 调用窗口按钮，这里注入一个同名对象，把调用转发到 Rust 侧的 tao 窗口。

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Window, WindowBuilder},
};
use wry::{http::Request, WebViewBuilder};

/// 从 WebView 发来的窗口指令。
#[derive(Debug, Clone)]
pub enum ShellCommand {
    Minimize,
    ToggleMaximize,
    Close,
    Drag,
    /// 窗口级全屏切换。HTML5 `requestFullscreen()` 在 WebView2 无边框窗口里恒抛
    /// `TypeError: not granted`（没有浏览器 UI，Chromium 拒绝授权），所以「全屏播放」
    /// 改由 tao 原生全屏实现，视觉等价且不依赖页面权限。
    ToggleFullscreen,
    /// 前端显式设定全屏（Esc / 快捷键想关掉时用），避免与内部状态猜测打架。
    SetFullscreen(bool),
    OpenUrl(String),
    /// 前端心跳上报：屏上是否还有已解码的媒体画面（**不是**「是否正在播放」）。
    /// 只有它为 false 且静置几秒后，才会去回收 GPU 进程（见 gpu_reclaim.rs）。
    /// 暂停但画面仍在时必须为 true —— 否则回收会把画面弄黑并让视频永久 err=3。
    MediaActive(bool),
    /// 把窗口从最小化/后台拉回前台并聚焦。
    ///
    /// 用途：点系统通知时（`Notification.onclick`）用户期望看到应用窗口，
    /// 但 WebView2 里的 `window.focus()` 只能聚焦**渲染进程的页面**，
    /// 不会把已最小化的原生窗口还原，也不会抢系统前台焦点。
    /// 所以前端经桥转过来，由 tao 侧做 `set_minimized(false)` + `set_focus()`。
    Focus,
    /// 前端首帧已渲染完成（React 第一次 commit + 一帧绘制之后）。
    ///
    /// 为什么要它：窗口原先在第一个 `MainEventsCleared` 就 `set_visible(true)`，
    /// 那时 webview 才开始加载 index.html，用户看到的是「先白 → 再闪一下占位页 →
    /// 才出真实界面」。改成等前端主动报到再显示，用户第一次看到窗口就是完整界面。
    /// 为防止前端异常导致窗口永不出现，事件循环里还有一个兜底超时。
    UiReady,
    /// 真正的「立即重启」。由 `/api/restart_app`（更新对话框最后一步）经
    /// [`request_restart_soon`] 送到这里，事件循环走「收尾 → 拉起新实例 → 退出」。
    ///
    /// 为什么必须绕到事件循环：`wry::WebView` 与窗口都不是 `Send`，只能在主线程
    /// 上拆；而 axum 后端跑在另一个线程的 tokio 运行时里，它自己既不能 teardown
    /// 也不能拉起干净的新实例（旧实例的音频/子进程会和新实例叠在一起）。
    Restart,
}

/// axum 线程要把「重启」送进 tao 的主事件循环，而 `EventLoopProxy` 只在
/// [`run`] 里创建过一次。这里存一份克隆，供 HTTP 侧使用。
static SHELL_PROXY: OnceLock<EventLoopProxy<ShellCommand>> = OnceLock::new();

/// 重启请求只会被受理一次（前端连点、多个窗口同时点都不该拉起两个实例）。
static RESTART_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 请求主线程重启应用；`after` 是故意延迟，用来让调用方的 HTTP 响应先冲刷出去。
///
/// 返回 `Err` 表示此刻压根没法自动重启（事件循环还没起来 / 已在退出 / 无窗口
/// 的 `--headless` 模式）。调用方必须把 `Err` 如实告诉用户，**不能**再回
/// `success:true` —— 之前 `/api/restart_app` 就是这么干的：回一句
/// 「请手动重启程序使改动生效」却什么也没做，前端 `Ru()` 只认 `success !== false`，
/// 于是对话框显示「已重启」，实际用户还得自己去关掉再打开。
pub fn request_restart_soon(after: Duration) -> Result<(), String> {
    // `--headless` / `--server` 根本不进事件循环（`main.rs` 里那条分支只保活），
    // 先明确拒掉，别让用户等一个永远不会出现的窗口。
    if std::env::args().any(|a| a == "--headless" || a == "--server") {
        return Err("当前是 --headless 后端模式，没有窗口可重启；请手动重启该进程".to_string());
    }
    let proxy = SHELL_PROXY
        .get()
        .ok_or_else(|| "窗口事件循环尚未就绪，无法自动重启；请手动关闭并重新打开程序".to_string())?
        .clone();
    // 已经在排队就直接回成功：用户连点两下「立即重启」不该看到一条「重启失败」，
    // 他要的效果（重启）确实正在发生。
    if RESTART_REQUESTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Ok(());
    }
    std::thread::Builder::new()
        .name("restart-soon".into())
        .spawn(move || {
            std::thread::sleep(after);
            if proxy.send_event(ShellCommand::Restart).is_err() {
                // 事件循环已经没了（正在退出）—— 放开闸门，让下次点击还能再试。
                RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
                eprintln!("[shell] 重启请求送不进事件循环（已在退出），忽略");
            }
        })
        .map_err(|err| {
            RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
            format!("无法安排重启：{err}")
        })?;
    Ok(())
}

/// 注入到页面的桥：模拟 pywebview 的 `window.pywebview.api`。
const BRIDGE_JS: &str = r#"
(() => {
  if (window.pywebview) return;
  const send = (payload) => {
    try { window.ipc.postMessage(JSON.stringify(payload)); } catch (e) {}
  };
  window.pywebview = {
    api: {
      minimize: () => send({ action: 'minimize' }),
      toggle_maximize: () => send({ action: 'toggle_maximize' }),
      close: () => send({ action: 'close' }),
      /// 窗口级全屏：页面里的 requestFullscreen() 在 WebView2 恒被拒，
      /// 所以按钮走这条桥，由 Rust 侧对 tao 窗口做原生全屏。
      toggle_fullscreen: () => send({ action: 'toggle_fullscreen' }),
      set_fullscreen: (value) => send({ action: 'set_fullscreen', value: !!value }),
      open_external_url: (url) => send({ action: 'open_url', url: String(url || '') }),
      /// 前端首帧已画出来（由 src/main.tsx 的 BootReady 在 rAF 之后调用）。
      /// Rust 侧收到后才把窗口显示出来，用户第一眼看到的就是完整界面，
      /// 不会先看到空白/黑白闪烁。
      ui_ready: () => send({ action: 'ui_ready' }),
      /// 点系统通知时把最小化/后台的窗口拉回前台（见 ShellCommand::Focus）。
      focus: () => send({ action: 'focus' }),
    },
  };
  // pywebview 靠 CSS 类名识别可拖拽区域，wry 需要在拖拽区按下时主动发起系统拖动。
  // ⚠ 必须排除可交互控件：Windows 上发起系统拖动会接管鼠标捕获，
  // 之后 mouseup/click 都不能送达页面 —— 侧边栏「收起」按钮就在品牌行的拖拽区里，
  // 之前每次按下都变成「拖动窗口」，按钮永远收不到 click，用户看到的就是
  // 「收起侧边栏点了没反应」。图标按钮都显式标了 WebkitAppRegion:no-drag，
  // 但那个属性 JS 读不到，所以按标签/属性判断。
  document.addEventListener('mousedown', (event) => {
    const target = event.target;
    if (!target || !target.closest) return;
    if (event.button !== 0) return;
    if (!target.closest('.pywebview-drag-region')) return;
    if (target.closest('button, a, input, textarea, select, [role="button"], [data-no-drag]')) return;
    send({ action: 'drag' });
  }, true);
})();
"#;

/// 媒体播放状态心跳：告诉 Rust 侧「现在有没有视频/音频在播」。
///
/// Rust 侧据此判断能否安全回收 GPU 进程（见 gpu_reclaim.rs）：
/// 播放中绝不动手，只有确认无播放且静置数秒后才会杀 GPU 进程让 Chromium 自愈。
///
/// 实现上用一个全局标记 + 500ms 轮询，而不是挂 play/pause 事件：
///  - 视频节点会被 React 反复创建销毁，事件监听会丢；
///  - 轮询读 `paused/ended/currentTime` 是可靠的事实来源（哪怕节点被换掉）。
/// 只有状态翻转时才 postMessage，避免每秒两次的 IPC 噪音。
///
/// ⚠ 判据是「屏上还有没有已解码的媒体画面」，不是「是否正在播放」。
/// 踩过的坑（实测）：视频**暂停但画面还在**时杀掉 GPU 进程，画面会立刻变黑
/// （截图亮度 64.7 → 17.9，41% 像素改变），并且视频永久进入 `err=3` 解码错误，
/// 再 play() 也无法恢复。所以只要还有节点持有 `currentSrc` 且 `readyState > 0`，
/// 就必须当成「有画面」而禁止回收。只有播放器关闭、节点被卸载（`currentSrc` 为空）
/// 之后才允许回收。
const MEDIA_WATCH_JS: &str = r#"
(() => {
  if (window.__mediaWatch) return;
  window.__mediaWatch = true;
  let last = null;
  // 判据是「屏上是否还有已解码、且占屏面积够大的画面」，而不是「是否在播放」：
  //   - 只看播放态 → 暂停但画面还在屏上时杀掉 GPU 进程会让画面变黑（曾实测
  //     lum 64.68→17.95、41% 像素改变），且视频永久 err:3 不可恢复；
  //   - 只看 readyState>0 → 下载列表里的作品缩略图全是 <video>（72x96，paused
  //     但 currentSrc 有值、readyState=4），会让回收永远不触发（实测关掉播放器
  //     后 20 秒 priv 仍是 418MB，GPU 进程纹丝不动）。
  // 所以：正在播放（video/audio）算活跃；暂停时按渲染面积判定，5% 屏面积以上
  // 算「画面还在屏上」，缩略图（约 0.7%）不算。
  const MIN_AREA_RATIO = 0.05;
  const active = () => {
    for (const n of document.querySelectorAll('video, audio')) {
      if (!n.currentSrc || n.readyState <= 0) continue;
      if (!n.paused && !n.ended) return true;
      const r = n.getBoundingClientRect();
      if (r.width * r.height >= MIN_AREA_RATIO * window.innerWidth * window.innerHeight) return true;
    }
    return false;
  };
  setInterval(() => {
    const now = active();
    if (now === last) return;
    last = now;
    try { window.ipc.postMessage(JSON.stringify({ action: 'media_active', active: now })); } catch (e) {}
  }, 500);
})();
"#;

/// 音频守卫：保证「同一时刻只有一个媒体元素出声」，并清理脱离 DOM 的孤儿元素。
///
/// 修的是「回声 / 暂停后仍有声音」这个反复复发的缺陷。实测证据（CDP + WASAPI）：
///  - 启动后页面上出现过 2 个**已从 DOM 移除、却仍在播放**的 `<video>`
///    （`isConnected=false`、`paused=false`、`muted=false`、`volume=1`、
///    `currentTime` 持续递增），它们与屏上那个播放器同源同 `video_id`；
///  - 此时 WASAPI 音频会话峰值持续 0.96~1.00，用户听到的就是两路重叠的同一段声音；
///  - 用户点暂停只会暂停**当前**那个元素，孤儿元素照旧出声
///    —— 这正是「暂停了还有声音」。
///
/// 根因不是播放器逻辑写错，而是 Chromium 的媒体管线**不随 DOM 摘除而停止**：
/// React 换掉 `<video>` 节点后，旧元素失去引用却仍在解码出声。
/// 前端只在播放器内部做清理，覆盖不到其它组件（列表悬停预览、详情页、下载预览）
/// 以及 React 卸载时序，所以这里放到 WebView 初始化脚本里做全局兜底：
///  ① 从 `document.createElement` / `play()` / `pause()` 三个入口登记所有媒体元素；
///  ② 每 400ms 扫描一次：脱离 DOM 的元素立刻 `pause()` + 清 `src` + `load()` 释放；
///  ③ 只在「≥2 个元素同时出声」时才静音多余的那些，保留可见面积最大的一个
///     —— 这样不会破坏 BGM 这类应用自身设计（播放 BGM 时视频已被应用静音，只剩 1 路）。
pub(crate) const AUDIO_GUARD_JS: &str = r#"
(() => {
  if (window.__bdAudioGuard) return;
  window.__bdAudioGuard = true;
  const P = HTMLMediaElement.prototype;
  const mutedDesc = Object.getOwnPropertyDescriptor(P, 'muted');
  const origPlay = P.play;
  const origPause = P.pause;
  const tracked = new Set();

  // 可观测计数：外部（自动化验收 / 调试）能看出守卫到底有没有动作过。
  const stats = { orphans: 0, muted: 0, nudges: 0, reloads: 0 };
  window.__bdMediaGuardStats = stats;

  const remember = (el) => { try { tracked.add(el); } catch (e) {} };

  // ① 三个入口登记元素：创建、播放、暂停
  const origCreate = document.createElement.bind(document);
  document.createElement = function (name) {
    const el = origCreate.apply(document, arguments);
    if (name && /^(video|audio)$/i.test(String(name))) remember(el);
    return el;
  };

  const area = (el) => {
    try {
      const r = el.getBoundingClientRect();
      return Math.max(0, r.width) * Math.max(0, r.height);
    } catch (e) { return 0; }
  };
  const audible = (el) => !el.muted && el.volume > 0 && !el.paused && !el.ended;

  // ② 孤儿清理：脱离 DOM 的媒体元素必须停播并释放
  const sweepOrphans = () => {
    for (const el of tracked) {
      if (el.isConnected) continue;
      try {
        if (!el.paused) { origPause.call(el); stats.orphans++; }
        if (el.getAttribute('src') || el.currentSrc) {
          el.removeAttribute('src');
          for (const s of Array.from(el.querySelectorAll('source'))) s.removeAttribute('src');
          el.load();
        }
      } catch (e) {}
      tracked.delete(el);
    }
  };

  // ③ 单音源仲裁：只在「多个**可见**元素同时出声」时介入。
  //    ⚠ 刻意排除 area==0 的隐藏元素：应用自己有一个隐藏的 BGM <audio>
  //    （class="hidden"、0x0），它的出声/静音由播放器内部的 tt/Bt 逻辑管理，
  //    守卫若去抢着静音它，就会和播放器每 400ms 互相覆盖，BGM 变成一断一续。
  //    这里只负责「屏上有两个都在响」这种用户能直接听到回声的情形。
  const arbitrate = () => {
    const live = [];
    for (const el of tracked) {
      if (!el.isConnected || !audible(el)) continue;
      if (area(el) <= 0) continue;
      live.push(el);
    }
    if (live.length < 2) return;
    live.sort((a, b) => area(b) - area(a));
    for (let i = 1; i < live.length; i++) {
      try { mutedDesc.set.call(live[i], true); stats.muted++; } catch (e) {}
    }
  };

  // ④ 卡死看门狗：实测存在「视频冻结但 CPU 照烧」的状态。
  //
  //    2026-12-05 实测（1080p 播放中，CDP 每 2s 采样一次）：
  //      ct=24.2 连续 150 秒纹丝不动、paused=false、readyState=2、
  //      buffered 只到 26.2，而 renderer 11% + gpu 8% 单核**全程照跑**。
  //    用户看到的就是「卡住不动还一直吃 CPU」。
  //    前端的 bundle 里 `stalled` / `waiting` / `timeupdate` / 媒体 onError
  //    命中数全是 0 —— 它根本没有从「卡住」里恢复的代码，一卡就是永久。
  //    所以恢复动作只能放在这一层。
  //
  //    实测的两种形态（都是「界面显示在播、位置不动、CPU 照烧」）：
  //      形态A：readyState=2、networkState=2、buffered 冻在 26.2
  //      形态B：readyState=4（看起来完全健康）、currentTime 冻死，
  //             此时一 seek 就 `seeking=true` 永不结束
  //    所以判据里刻意**不**包含 readyState，只认「位置和缓冲都不动」：
  //      · 必须 !paused && !ended（用户没暂停、也没播完）
  //      · currentTime 与上次相比变化 < 0.05s
  //      · buffered.end 也没有前进（> 0.5s 才算前进）
  //    8 秒：轻推一下 currentTime，让 demuxer 重新发请求（无害，可回退）。
  //    20 秒：同源重载并回到原位置（此时已经确定不是短暂抖动）。
  //    同一元素 30 秒内最多动一次，避免把「网速慢」误判成卡死而反复重载。
  const stallState = new WeakMap();
  const lastKick = new WeakMap();
  const STALL_NUDGE_MS = 8000;
  const STALL_RELOAD_MS = 20000;
  const STALL_COOLDOWN_MS = 30000;
  const STALL_SEEK_MS = 12000;

  // 缓冲已到达的终点（`buffered.end` 的最大值）。用它区分两种看起来一样的停顿：
  //   · 真卡死：currentTime 不动 **且** buffered.end 也一动不动（上游流断了）
  //   · 慢网缓冲：currentTime 不动，但 buffered.end 仍在缓慢增长（正常，绝不干预）
  // 只在「两者都不动」时才认定卡死。这条判据正是实测现场的特征：
  // 那 150 秒里 ct 冻在 24.2，buffered 也冻在 26.2。
  const bufferedEnd = (el) => {
    try {
      let end = 0;
      for (let i = 0; i < el.buffered.length; i++) {
        const e = el.buffered.end(i);
        if (e > end) end = e;
      }
      return end;
    } catch (e) { return 0; }
  };

  const watchStall = () => {
    const now = Date.now();
    for (const el of tracked) {
      if (!el.isConnected || el.tagName !== 'VIDEO') continue;
      if (el.paused || el.ended) {
        stallState.delete(el);
        continue;
      }
      // seeking 卡住是另一种死法：实测 `seeking=true` 可以永久不结束（见下），
      // 界面就一直转圈。超过 STALL_SEEK_MS 还没 seek 完就重载。
      if (el.seeking) {
        const srec = stallState.get(el);
        if (!srec || !srec.seekSince) {
          stallState.set(el, { ct: el.currentTime, since: now, be: bufferedEnd(el), seekSince: now });
          continue;
        }
        if (now - srec.seekSince < STALL_SEEK_MS) continue;
        if (now - (lastKick.get(el) || 0) <= STALL_COOLDOWN_MS) continue;
        stats.reloads++;
        lastKick.set(el, now);
        stallState.delete(el);
        try {
          const pos = srec.ct;
          const src = el.currentSrc || el.getAttribute('src');
          if (src) {
            el.setAttribute('src', src);
            el.load();
            el.currentTime = pos;
            const p = origPlay.call(el);
            if (p && typeof p.catch === 'function') p.catch(() => {});
          }
        } catch (e) {}
        continue;
      }
      // 注意：这里**不**用 `readyState` 做判据。实测有两种卡死形态，
      // 第二种 `readyState=4`（HAVE_ENOUGH_DATA，看上去完全健康）但 currentTime
      // 冻死、seek 之后 `seeking=true` 永不结束 —— 靠 readyState 会漏掉它。
      // 唯一可靠的信号是「播放位置和缓冲终点都不动」。
      const ct = el.currentTime;
      const be = bufferedEnd(el);
      const rec = stallState.get(el);
      // ct 动了，或缓冲还在前进 ⇒ 不是卡死，重新计时。
      if (!rec || Math.abs(rec.ct - ct) > 0.05 || be > rec.be + 0.5) {
        stallState.set(el, { ct: ct, since: now, be: be });
        continue;
      }
      const stuck = now - rec.since;
      const cooled = now - (lastKick.get(el) || 0) > STALL_COOLDOWN_MS;

      // 轻推只对「数据已经在缓冲里、播放却停住」有效（实测形态A：ct=24.2 而
      // buffered 冻在 26.2，前面还有 2 秒数据没被消费）。此时改一下 currentTime
      // 会让 demuxer 重新取一次，通常立刻就恢复。
      //
      // 反过来，如果 ct 已经顶到缓冲末端（ct + 0.5 >= be），那就是网络没供上，
      // 轻推没有任何意义 —— 而且会把播放器推进 `seeking=true`，在慢网下要好几秒
      // 才退出来，等于自己制造了一次卡顿。这种情况直接等到 20 秒去做重载。
      const hasAhead = be - ct > 0.5;
      if (hasAhead && stuck >= STALL_NUDGE_MS && stuck < STALL_RELOAD_MS && cooled) {
        lastKick.set(el, now);
        stats.nudges++;
        try { el.currentTime = ct + 0.001; } catch (e) {}
      }

      if (stuck >= STALL_RELOAD_MS && cooled) {
        lastKick.set(el, now);
        stats.reloads++;
        stallState.delete(el);
        try {
          const pos = ct;
          const src = el.currentSrc || el.getAttribute('src');
          if (src) {
            el.setAttribute('src', src);
            el.load();
            el.currentTime = pos;
            const p = origPlay.call(el);
            if (p && typeof p.catch === 'function') p.catch(() => {});
          }
        } catch (e) {}
      }
    }
  };

  const tick = () => { sweepOrphans(); arbitrate(); watchStall(); };
  setInterval(tick, 400);

  P.play = function () {
    remember(this);
    const r = origPlay.apply(this, arguments);
    try {
      if (r && typeof r.then === 'function') {
        r.then(() => { sweepOrphans(); arbitrate(); }, () => {});
      } else {
        sweepOrphans(); arbitrate();
      }
    } catch (e) {}
    return r;
  };
  P.pause = function () {
    remember(this);
    return origPause.apply(this, arguments);
  };

  try {
    new MutationObserver(() => { arbitrate(); }).observe(document.documentElement, {
      childList: true, subtree: true,
    });
  } catch (e) {}

  try { document.querySelectorAll('video, audio').forEach(remember); } catch (e) {}
})();
"#;

/// 弹幕动画豁免：把全局 `prefers-reduced-motion` 压扁规则从弹幕层里摘出去。
///
/// 缺陷现象（用户报「弹幕好像没有了」）与实测证据（CDP，2026-12-11）：
///  - 后端与前端链路都是好的：`/api/get_danmaku` 有数据，`Gl` 收到 30~427 条，
///    节点也确实挂进了 `[data-danmaku-items]` 容器；
///  - 但 MutationObserver 看到每个节点**挂上 25~32ms 就被摘掉**，
///    `animationstart` 与 `animationend` 落在同一毫秒（`elapsed: 0`），
///    容器 `data-danmaku-active` 恒为 0 —— 也就是「闪一下就没了」，
///    在 60fps 下等于看不见；
///  - 节点 inline 写的是 `animation: better-douyin-danmaku-fly 10.574s …`，
///    而 `getComputedStyle().animationDuration === "1e-05s"`；
///  - `matchMedia('(prefers-reduced-motion: reduce)').matches === true`（本机 WebView2
///    上报了「减少动态效果」），前端样式表里有一条全局规则
///    `@media(prefers-reduced-motion:reduce){*,:before,:after{animation-duration:.01ms!important;…}}`
///    （`web/assets/style-1Xp1QAWt.css`）。
///  于是弹幕动画被压成 0.01ms → `animationend` 立即触发 → 前端 `onAnimationEnd`
///  的剪枝回调把节点删掉。弹幕不是没数据，是被自己的无障碍规则秒删。
///
/// 为什么必须在 CSSOM 里**改掉原规则**，而不是追加一条新规则：
///  - 原声明带 `!important`，而弹幕的时长写在元素的 inline style 上，
///    inline 普通声明永远输给作者 `!important`，所以「再加一条规则」救不回来
///    （实测追加 `@media{*:not([data-danmaku-items])…}` 后 item 仍为 `1e-05s`）；
///  - 只能把原规则的选择器从 `*` 改成 `*:not([data-danmaku-items]):not([data-danmaku-items] *)`，
///    让它**不再匹配**弹幕容器及其子树。实测改完后容器内 `10.574s`、
///    容器外对照元素仍为 `1e-05s`（其余无障碍行为原样保留）。
///
/// 同时 `web/assets/style-1Xp1QAWt.css` 里那条规则已被直接改写成同样的选择器，
/// 这里做运行时兜底：万一以后前端样式重新构建、把文件改回去，这一层仍然生效。
pub(crate) const DANMAKU_MOTION_JS: &str = r#"
(() => {
  if (window.__bdDanmakuMotion) return;
  window.__bdDanmakuMotion = true;

  const EXCLUDE = '[data-danmaku-items]';
  const SEL = '*:not(' + EXCLUDE + '):not(' + EXCLUDE + ' *)';

  const patch = () => {
    let patched = 0;
    for (const sheet of Array.from(document.styleSheets || [])) {
      let rules;
      try { rules = sheet.cssRules; } catch (e) { continue; }   // 跨域表读不到，跳过
      if (!rules) continue;
      for (const rule of Array.from(rules)) {
        if (!rule || rule.type !== CSSRule.MEDIA_RULE) continue;
        const media = (rule.media && rule.media.mediaText) || '';
        if (!/prefers-reduced-motion\s*:\s*reduce/.test(media)) continue;
        for (const inner of Array.from(rule.cssRules || [])) {
          const style = inner.style;
          if (!style) continue;
          // 只认那条「把所有元素的动画压成 0.01ms」的全局规则。
          if (!style.getPropertyValue('animation-duration')) continue;
          if (!/\*/.test(inner.selectorText || '')) continue;
          if ((inner.selectorText || '').indexOf(EXCLUDE) !== -1) continue;  // 幂等
          const decl = [];
          for (const prop of ['transition-duration', 'animation-duration', 'animation-iteration-count']) {
            const v = style.getPropertyValue(prop);
            if (v) decl.push(prop + ':' + v + '!important');
          }
          if (!decl.length) continue;
          const css = SEL + ',::before,::after{' + decl.join(';') + '}';
          try {
            const idx = Array.prototype.indexOf.call(rule.cssRules, inner);
            rule.deleteRule(idx);
            rule.insertRule(css, idx);
            patched++;
          } catch (e) {}
        }
      }
    }
    return patched;
  };

  const run = () => { try { if (patch()) window.__bdDanmakuMotionPatched = true; } catch (e) {} };

  run();
  try { document.addEventListener('DOMContentLoaded', run, { once: true }); } catch (e) {}
  try { window.addEventListener('load', run, { once: true }); } catch (e) {}
  // 样式表可能比本脚本晚到（link 后插入 / SPA 换页），用 head 变更 + 定时兜底重跑。
  try {
    new MutationObserver(run).observe(document.documentElement, { childList: true, subtree: true });
  } catch (e) {}
  let n = 0;
  const timer = setInterval(() => { run(); if (++n >= 60) clearInterval(timer); }, 1000);
})();
"#;

fn parse_command(body: &str) -> Option<ShellCommand> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    match value.get("action")?.as_str()? {
        "minimize" => Some(ShellCommand::Minimize),
        "toggle_maximize" => Some(ShellCommand::ToggleMaximize),
        "close" => Some(ShellCommand::Close),
        "drag" => Some(ShellCommand::Drag),
        "toggle_fullscreen" => Some(ShellCommand::ToggleFullscreen),
        "set_fullscreen" => Some(ShellCommand::SetFullscreen(
            value.get("value").and_then(|v| v.as_bool()).unwrap_or(false),
        )),
        "open_url" => Some(ShellCommand::OpenUrl(
            value.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        )),
        "media_active" => Some(ShellCommand::MediaActive(
            value.get("active").and_then(|v| v.as_bool()).unwrap_or(false),
        )),
        "focus" => Some(ShellCommand::Focus),
        "ui_ready" => Some(ShellCommand::UiReady),
        _ => None,
    }
}

/// 从编译进二进制的 icon.ico 解出 tao 需要的 RGBA 图标。
///
/// 任务栏图标由窗口图标决定，所以必须在 WindowBuilder 上挂；只给 exe 加资源
/// 图标（build.rs 里那份）在无边框窗口下并不生效。
fn load_window_icon() -> Option<tao::window::Icon> {
    const ICO: &[u8] = include_bytes!("../icon.ico");
    let image = image::load_from_memory(ICO).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    tao::window::Icon::from_rgba(image.into_raw(), width, height).ok()
}

/// 启动桌面窗口，阻塞直到窗口关闭。
/// 上一轮遗留的 WebView2 孤儿回收（第 1 层，尽力而为的启动前清扫）。
///
/// 场景（2026-12-02 实测）：宿主被强杀后，它的 WebView2 树变成孤儿继续持有
/// `webview2_data/EBWebView` 的锁与调试端口。新宿主启动后建不出 view，
/// `ui_ready` 永不到达，窗口永远不显示 —— 表现为「双击没反应 / 无响应」。
///
/// 新版有 `job_object::adopt_children` 兜底，但**旧版留下的孤儿**不受新 job 约束，
/// 而且用户升级/手工 kill 的历史进程也一样。所以启动前先按「可执行文件目录 +
/// webview2_data + 同一 user-data-dir」认出自己的孤儿并清掉。
///
/// 判定只认 `--user-data-dir` 指向本程序的 `webview2_data`，绝不按进程名乱杀
/// （机器上同名 `msedgewebview2.exe` 属于别的程序，杀掉会伤到它们）。
#[cfg(target_os = "windows")]
fn reap_stale_webview_children() {
    use std::process::Command;

    let data_dir = crate::config::Config::webview_data_dir();
    let marker = match data_dir.canonicalize() {
        // ★ 必须剥掉 `\\?\` 前缀。Windows 上 `canonicalize()` 返回的是
        // `\\?\D:\...`（verbatim 路径），而进程命令行里的 `--user-data-dir`
        // 是普通路径 `D:\...`。直接比对永远不相等 —— 2026-12-02 实测就是因为
        // 这个前缀，孤儿清扫一次都没生效，9223 端口一直被旧进程占着。
        Ok(p) => {
            let raw = p.to_string_lossy().to_lowercase();
            raw.strip_prefix("\\\\?\\").unwrap_or(&raw).to_string()
        }
        // 目录还没建出来就没什么可清的。
        Err(_) => return,
    };

    // 用 PowerShell 查命令行并只杀匹配项：命令行要读 PEB，交给系统工具更稳，
    // 而且这条路径只在启动时跑一次，性能无关。
    // 注意：这里刻意不在 -Filter 里嵌套双引号 —— Rust 字符串里的 \" 会被还原成
    // 裸引号，把 PowerShell 命令切碎（编译期就炸）。改用 Where-Object 按进程名过滤，
    // 语义一样且引号层次干净。
    let script = format!(
        "$m = '{marker}'; \
         Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | \
         Where-Object {{ $_.Name -eq 'msedgewebview2.exe' -and $_.CommandLine -and $_.CommandLine.ToLower().Contains($m) }} | \
         ForEach-Object {{ \
           try {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction Stop; Write-Output (\"killed \" + $_.ProcessId) }} \
           catch {{ }} \
         }}"
    );
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let killed: Vec<&str> = text
                .lines()
                .filter(|l| l.trim_start().starts_with("killed "))
                .collect();
            if !killed.is_empty() {
                eprintln!(
                    "[shell] 启动前清掉 {} 个上一轮遗留的 WebView2 孤儿进程",
                    killed.len()
                );
                // 让内核把句柄真正释放掉，否则紧接着建 view 还是可能撞锁。
                std::thread::sleep(std::time::Duration::from_millis(600));
            }
        }
        Err(err) => eprintln!("[shell] 孤儿清扫未执行（无害）：{err}"),
    }
}

#[cfg(not(target_os = "windows"))]
fn reap_stale_webview_children() {}

pub fn run(url: String) -> wry::Result<()> {
    reap_stale_webview_children();
    let event_loop = EventLoopBuilder::<ShellCommand>::with_user_event().build();
    let proxy: EventLoopProxy<ShellCommand> = event_loop.create_proxy();
    // ★ 2026-12-13：给 HTTP 侧留一个入口，`/api/restart_app` 才能真的重启。
    // 只在第一次成功时写入；重复 `run()`（正常不会发生）保留先前的代理，
    // 反正旧事件循环已经退出，`send_event` 会自己报错。
    let _ = SHELL_PROXY.set(proxy.clone());

    let window: Window = WindowBuilder::new()
        .with_title("抖音")
        .with_window_icon(load_window_icon())
        .with_inner_size(LogicalSize::new(1280.0, 800.0))
        .with_min_inner_size(LogicalSize::new(960.0, 600.0))
        .with_decorations(false)
        .with_visible(false)
        .build(&event_loop)
        .expect("create window");

    let data_dir = crate::config::Config::webview_data_dir();
    let mut web_context = wry::WebContext::new(Some(data_dir));

    let mut builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_url(&url)
        .with_devtools(cfg!(debug_assertions))
        // 白屏消除（第 1 层）：WebView2 在文档加载出来之前画的是「透明/白」底，
        // 而窗口是无边框深色应用，两者之间那一下白闪非常刺眼。把 WebView 自身
        // 的背景色设成与前端占位页/主体一致的 #0e0e14，加载期间看到的就是应用
        // 自己的深色底，不再有白色。
        .with_background_color((0x0e, 0x0e, 0x14, 0xff))
        .with_initialization_script(BRIDGE_JS)
        .with_initialization_script(MEDIA_WATCH_JS)
        .with_initialization_script(AUDIO_GUARD_JS)
        .with_initialization_script(DANMAKU_MOTION_JS)
        .with_new_window_req_handler(|url, _features| {
            // 站外链接交给系统浏览器，避免在内嵌窗口里打开无关页面。
            let _ = open_in_browser(&url);
            wry::NewWindowResponse::Deny
        })
        .with_ipc_handler(move |request: Request<String>| {
            if let Some(cmd) = parse_command(request.body()) {
                let _ = proxy.send_event(cmd);
            }
        });

    // 内存优化：单渲染进程 + 关掉不必要的合成特性（上一轮 Python 版实测同参数省 100~150MB）。
    #[cfg(target_os = "windows")]
    {
        use wry::WebViewBuilderExtWindows;
        // 默认参数说明（全部为实测结论，2026-11 压测数据见下）：
        //  - 不要用 --single-process！实测它会 CPU 帧率从 27fps 掉到 1.5fps：
        //    GPU 进程、合成器、渲染器挤在同一个进程里，1080p 解码和合成互相阻塞，
        //    播放"非常卡"。省下的 200MB 换来完全不能看，不可接受。
        //  - renderer-process-limit=1：只保留一个渲染进程（7 进程 → 7~8 进程但只有 1 个渲染器）；
        //  - no-zygote：不再预留 zygote 常驻进程；
        //  - enable-low-end-device-mode：实测掉内存约 75MB 且帧率不变（27fps），安全的省内存项；
        //  - 关掉遮挡计算/翻译/前进后退缓存/媒体路由/优化提示等用不到的特性；
        //  - 限制 JS 堆与磁盘/媒体缓存，避免长时播放把缓存堆到几百 MB。
        // 实测对比（1080p 播放中 / 空闲，priv=私有提交字节数，这才是真实占用）：
        //    single-process            1.5fps   680MB / 282MB
        //    多进程 + low-end          29.3fps  399MB / 169MB   ← 当前默认（priv 口径）
        //    多进程 无 low-end         25.1fps  818MB / 472MB（ws 口径，旧测量）
        //    --disable-gpu            2.1fps   797MB / 384MB（禁用硬件解码，反而更慢）
        // 注意：绝对不要加 --disable-gpu，那是软件解码，画面糊且掉到 2fps。
        // 注意：ws（working set）会把共享页重复计数，比真实占用高 2~3 倍；
        //      判断内存请用 priv（私有提交），或杀进程前后 available 差值。
        // ★ 三档预设（环境变量 BD_PROFILE=quality|balanced|memory，默认 quality）
        //
        // 播放态内存的大头是 GPU 进程（解码帧 + 合成纹理，实测 242~359MB，
        // 随视频内容波动），把它压下去的唯一手段是牺牲显示质量。所以提供三档，
        // 默认仍是画质优先（用户明确要求"不能比网页端差"），其余两档由用户自选：
        //
        //   quality （默认）：不碰任何影响画面的开关，硬件解码 + GPU 合成全开
        //                    实测 空闲 ~180~196MB / 播放 438~570MB，1080p 30fps 0 掉帧
        //   balanced        ：只压 GPU 纹理预算到 128MB（可能轻微降采样），
        //                    栅格化与 canvas 仍走 GPU
        //   memory          ：压纹理预算到 64MB + 2D 栅格化/canvas 改 CPU
        //                    （文字发虚、弹幕拖影），换 空闲 ~206MB / 播放 ~375~490MB
        //
        // 任何时候 BD_WEBVIEW2_FLAGS 显式给出时，完全以它为准（预设不生效）。
        let profile = std::env::var("BD_PROFILE")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let profile_flags = match profile.as_str() {
            "memory" => concat!(
                " --force-gpu-mem-available-mb=64 --gpu-program-cache-size-kb=256",
                " --disable-gpu-rasterization --disable-accelerated-2d-canvas"
            ),
            "balanced" => " --force-gpu-mem-available-mb=128 --gpu-program-cache-size-kb=512",
            _ => "",
        };
        let low_end = std::env::var("BD_LOW_END").map(|v| v != "0").unwrap_or(true);
        let extra = std::env::var("BD_WEBVIEW2_FLAGS").unwrap_or_else(|_| {
            // ★ 画质优先原则（用户明确要求「画质不能降，不能比网页端差」）：
            //   以下这些"省内存"参数实测确实能把播放态从 510MB 压到 375MB，
            //   但它们都会降低显示质量，**一律不用**：
            //     --disable-gpu-rasterization      页面 2D 改 CPU 栅格化，文字/图标发虚
            //     --disable-accelerated-2d-canvas  弹幕等 canvas 走软件绘制，拖影
            //     --force-gpu-mem-available-mb=64  强行压缩 GPU 纹理预算，视频可能被降采样
            //     --enable-low-end-device-mode     低端设备模式，会降低动画与合成质量
            //     --disable-gpu-compositing        实测直接掉到 3.8fps，完全不可用
            //     --disable-accelerated-video-decode  软件解码，画面糊
            //   → 只保留"对画质无影响"的那一类：JS 堆上限、后台网络、崩溃上报、磁盘缓存。
            //   硬件解码（D3D11VA）与 GPU 合成全部保持默认开启，清晰度最高可到源文件上限。
            let mut flags = String::from(concat!(
                "--no-zygote --renderer-process-limit=1 ",
                // ★ 2026-12-06 修「渲染进程长期空转 300% 单核 + 主线程卡死」：
                //
                // 旧写法 `--js-flags=--max-old-space-size=64 --max-semi-space-size=2`
                // 有两个叠加缺陷：
                //  ① 值里**带空格**，Chromium 按空格切分命令行，于是
                //     `--max-semi-space-size=2` 被当成独立开关丢掉，实际只生效了
                //     `--max-old-space-size=64`（实测 renderer 命令行里 `--js-flags=`
                //     后面直接接 `--video-capture-use-gpu-memory-buffer`）。
                //  ② 剩下的 64MB old space 把 V8 逼进了「GC 活锁」：Blink 把媒体
                //     缓冲/帧池作为 external memory 上报给 V8，V8 拿它跟很小的
                //     堆上限比，于是持续触发全量 GC。
                //
                // 证据（都是本机实测）：
                //  · 空转时 Chrome Tracing 聚合：V8.GC_MC_BACKGROUND_MARKING 9.8%、
                //    GCIncrementalMarking 2.3%、BACKGROUND_SWEEPING 1.3%、
                //    MajorGC/GCFinalizeMC/MARK_COMPACTOR… 合计 GC 相关 > 35%，
                //    正好对上线程归因里 7 个 `ThreadPoolForegroundWorker`
                //    各烧 17~50% 单核（并发标记/清扫就跑在这个池子上）。
                //    其余 top 项 Edge_RunTask / ThreadPool_RunTask / RunTask 同源。
                //  · `_gcwatch.py` 每 30s 采一次 tracing：空转那一格里
                //    **3 秒内 MajorGC=141 次**（≈47 次/秒）、mark 事件 1233/s。
                //  · 决定性对照 `_heap1.py`：视频正常播放、CPU 已 300% 时，
                //    手动 `HeapProfiler.collectGarbage` 一次 ⇒ CPU 立刻掉到 3~26%，
                //    视频一秒没卡（currentTime 继续走、paused=false）。
                //    ⇒ 不是解码/网络/弹幕/音频守卫，就是 V8 在反复全量 GC。
                //
                // 修法：**直接不设 js-flags**，让 V8 用默认（按 deviceMemory=16GB
                // 自适应）。理由：前端实测只用到 22~37MB
                //（performance.memory: used 22MB / total 37MB、jsHeapSizeLimit 160MB），
                // 堆是按需增长，上限不等于占用 —— 压上限既省不下内存，
                // 又会诱发 external-memory 触发的 GC 风暴。
                // semi-space=2MB 更是纯负优化（64 位默认 16MB），只会提高 scavenge 频率。
                // 需要临时压堆调试时用 `BD_JS_MAX_OLD_SPACE=256` 显式给值。
                "--disable-features=CalculateNativeWinOcclusion,TranslateUI,",
                "BackForwardCache,MediaRouter,OptimizationHints,",
                // 这几个只是把辅助服务并进主进程，与画面无关。
                "SpareRendererForSitePerProcess,StorageServiceOutOfProcess,",
                "AudioServiceOutOfProcess,OptimizationGuideModelDownloading ",
                // 关掉的无害后台能力：首次运行向导、后台网络、组件更新、崩溃上报。
                "--no-first-run --disable-background-networking --disable-component-update ",
                "--disable-breakpad --disable-crash-reporter ",
                // 着色器磁盘缓存只影响二次启动速度，不影响画面。
                "--disable-gpu-shader-disk-cache ",
                "--disk-cache-size=33554432 --media-cache-size=16777216",
            ));
            // 诊断逃生门：需要复现「堆上限诱发 GC 风暴」时可显式给值，例如
            //   $env:BD_JS_MAX_OLD_SPACE='64'
            // 默认不给，让 V8 自适应。值里不能带空格，所以整串只用一条开关，
            // 而且用等号写法（Chromium 按空格切分参数，带空格的值会被截断）。
            if let Ok(mb) = std::env::var("BD_JS_MAX_OLD_SPACE") {
                let mb = mb.trim();
                if !mb.is_empty() && mb.chars().all(|c| c.is_ascii_digit()) {
                    flags.push_str(&format!(" --js-flags=--max-old-space-size={mb}"));
                }
            }
            flags.push_str(profile_flags);
            let _ = low_end; // 旧开关保留，三档预设已取代它
            flags
        });
        // 调试/自动化用：BD_CDP_PORT=9223 时开 CDP 端口。
        // ★ 这段必须放在 BD_WEBVIEW2_FLAGS 分支之外：显式传 flags 时
        //   unwrap_or_else 的闭包整个不执行，CDP 端口就会静默失效（曾踩过，
        //   测试脚本因此不得不手工补 --remote-debugging-port）。
        // 默认关闭，避免普通用户启动时白白多一个本地监听端口。
        let mut extra = extra;
        // ★ 必须无条件加上，且不能放进 BD_WEBVIEW2_FLAGS 的 default 闭包里。
        //
        // 踩坑（2026-11 实测）：Chromium 对 GPU 进程连续崩溃有内置上限（3 次）。
        // 我们的 gpu_reclaim 就是靠「杀 GPU 子进程让它重建」来回收显存高水位的，
        // 于是第三次回收之后 Chromium 判定「GPU 反复崩溃」，重建时直接带上
        // `--use-gl=disabled` 并**永久**关闭硬件加速：
        //   正常：WebGL = ANGLE/Intel HD 630 D3D11，dropped 0/1180，播放 33~54 core%
        //   退化：WebGL = NO_WEBGL、MSE.hevc = false、dropped 870/9446，
        //         播放 **166~176 core%**、priv 1058~1145MB（慢 3~5 倍）
        // 且只有重启整个应用才能恢复。实测 `_probe_glcrash.py` 连杀 3 次必现。
        // 这个开关就是让「崩溃次数」不再封顶，回收与硬件加速可以共存。
        if !extra.contains("--disable-gpu-process-crash-limit") {
            extra.push_str(" --disable-gpu-process-crash-limit");
        }
        if let Ok(port) = std::env::var("BD_CDP_PORT") {
            let port = port.trim();
            if !port.is_empty() && !extra.contains("--remote-debugging-port") {
                extra.push_str(&format!(" --remote-debugging-port={port}"));
            }
        }
        // 自己传 additional args 时 wry 不再补默认项，必须显式带上，否则自动播放会被拦。
        //
        // ★ 2026-12-03 修「--disable-features 被静默吞掉」：
        //   Chromium 对同一个 switch 只取**最后一个**值，重复给出时前面的整组失效。
        //   原来这里在 format! 前缀里写一组、{extra} 里又写一组，实测进程命令行里
        //   `--disable-features=` 只剩 1 次（前缀那组消失），也就是说
        //   msWebOOUI / msPdfOOUI / msSmartScreenProtection 这三个禁用项从未生效：
        //   浏览器进程仍会加载 SmartScreen 组件并拉起 PDF 内置 UI，白占内存与网络。
        //   现在把两组合并成一个参数，一次给出，谁都不会被丢。
        const BASE_DISABLED_FEATURES: &str =
            "msWebOOUI,msPdfOOUI,msSmartScreenProtection";
        let merged = if let Some(rest) = extra.strip_prefix("--disable-features=") {
            // extra 以 --disable-features 打头时，把它的值并到基础列表后面。
            let (vals, tail) = match rest.find(' ') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            };
            format!("{BASE_DISABLED_FEATURES},{vals}{tail}")
        } else if let Some(pos) = extra.find("--disable-features=") {
            // 出现在中段：把该开关整段摘出来，值并入基础列表。
            let after = &extra[pos + "--disable-features=".len()..];
            let (vals, tail) = match after.find(' ') {
                Some(i) => (&after[..i], &after[i..]),
                None => (after, ""),
            };
            let head = extra[..pos].trim_end();
            format!("{head} --disable-features={BASE_DISABLED_FEATURES},{vals}{tail}")
        } else {
            format!("--disable-features={BASE_DISABLED_FEATURES} {extra}")
        };
        builder = builder.with_additional_browser_args(format!(
            "--autoplay-policy=no-user-gesture-required {merged}"
        ));
    }

    let webview = builder.build(&window)?;

    // 孤儿回收（第 2 层，内核级）：
    //
    // WebView2 浏览器进程是宿主的直接子进程，但它不是我们 `Command::spawn` 出来的，
    // `spawn_tracked` 管不到。宿主一旦被强杀（任务管理器 / 调试时 kill / 崩溃），
    // 这棵树会变成孤儿继续跑，而且**继续持有 `webview2_data/EBWebView` 的配置目录
    // 锁和 BD_CDP_PORT**。下一个宿主启动时 view 建不出来，`ui_ready` 永不到达，
    // 窗口就永远不显示 —— 用户看到的是「双击没反应 / 无响应」，进程还在、HTTP 还通，
    // 但窗口消息泵什么都收不到。2026-12-02 实测就是这个故障。
    //
    // 建完 view 立刻把子进程收进带 KILL_ON_JOB_CLOSE 的 job：此后宿主无论怎么死，
    // 内核都会连 WebView2 树一起收掉，孤儿从设计上不再可能出现。
    // 这里必须放在 build 之后（那时浏览器进程才存在），且越早越好。
    #[cfg(target_os = "windows")]
    {
        let adopted = crate::job_object::adopt_children();
        if adopted > 0 {
            eprintln!("[job] 已把 {adopted} 个 WebView2 子进程纳入 job（宿主消失时一并终止）");
        }
    }
    #[cfg(target_os = "windows")]
    allow_notification_permission(&webview, port_of(&url));
    let window = Arc::new(window);
    // webview 句柄要留到事件循环里：窗口最小化 / 不可见时用 `set_visible(false)`
    // 停掉合成与呈现（实测播放态 GPU 的 3d 引擎占 19~22 % 整机，最小化后 CPU 完全不降）。
    let webview = Arc::new(webview);

    let window_for_event = window.clone();
    let webview_for_event = webview.clone();
    // 白屏消除（第 2 层）：窗口只在前端报到之后才显示。
    //
    // 原实现是在第一个 `MainEventsCleared` 就 `set_visible(true)`，那一刻 webview
    // 才刚开始加载 index.html —— 用户先看到一块空白，随后闪出「正在加载...」占位，
    // 再跳成真实界面。现在把「显示」推迟到前端首次 commit 之后（`ui_ready`），
    // 用户第一次看见窗口就是完整界面；下面是两条路径共用的定位+显示动作。
    let show_window = {
        let window = window.clone();
        move || {
            // 见 `fit_window_to_monitor` 的注释：高 DPI 下窗口逻辑尺寸会溢出屏幕。
            crate::shell::fit_window_to_monitor(&window);
            window.set_visible(true);
        }
    };
    let boot_started_at = Instant::now();
    // 兜底：前端崩溃/报错时不能真的永远不显示窗口（否则用户看到「双击没反应」）。
    // 冷启动实测约 1.2~4.3s 出首帧，取 3s 作为「再等等」的上限。
    const BOOT_SHOW_FALLBACK: Duration = Duration::from_secs(3);
    let mut shown = false;
    // 当前 webview 是否因「窗口不可见」被我们主动隐藏了。只有状态真的变化时才调
    // `set_visible`，否则每 tick 都调一次会让 WebView2 反复重建呈现树。
    let mut webview_hidden = false;
    let mut ticks: u64 = 0;
    // ★ 2026-12-06：`SetIsVisible` 是**同步跨进程 COM 调用**（host → WebView2 浏览器
    //   进程 UI 线程），没有超时。原来在「窗口可见」期间每个 tick（500ms）都调一次，
    //   等同于每秒给主线程埋 2 个可能无限期挂起的同步 IPC。
    //
    //   实测故障形态（m07336「现在无响应了怎么回事」）：宿主主线程永久阻塞 ——
    //   `SendMessageTimeout(WM_NULL, SMTO_BLOCK, 20000)` 等满 20,049ms 仍返回失败，
    //   `IsHungAppWindow=True`、17 个线程全部 Wait、`GetLastActivePopup` 返回自身
    //   （没有模态框），而同进程的浏览器进程 CDP 完全正常、渲染进程烧 310% 单核、
    //   系统整体 CPU 97~100%。也就是说：机器被 GC 风暴压满时，浏览器进程 UI 线程
    //   本身得不到调度，host 主线程就卡在这个没有超时的同步调用上。
    //
    //   现在改成自适应节奏：
    //     · 遮挡状态刚变成「可见」后的 `VISIBLE_REASSERT_TICKS` 个 tick 内，仍然每
    //       tick 重申一次 —— 这一步是必须的，`ShowWindow(SW_RESTORE)` 是异步生效的，
    //       我们可能在窗口真正还原前就拿到 `is_minimized()==false`，此时 WebView2 会
    //       丢掉那次 `SetIsVisible(true)`，页面就永久停在 `document.hidden===true`
    //       （实测 4 轮里 3 轮复现，限次数重试 12 次 ≈ 6s 仍然不够稳）。
    //     · 之后降为每 `VISIBLE_KEEPALIVE_TICKS` 个 tick 一次保活，把稳态下的
    //       跨进程调用从 2 次/秒降到 0.25 次/秒（8 倍），同时保留「controller 坏掉
    //       能被探针发现」的能力。
    const VISIBLE_REASSERT_TICKS: u64 = 6; // 3 秒 @500ms
    const VISIBLE_KEEPALIVE_TICKS: u64 = 8; // 4 秒 @500ms
    let mut visible_settle_ticks: u64 = 0;
    // 连续多少次 `SetIsVisible` **实际调用**失败就认定 WebView2 已死。
    // 稳态下每 4 秒才调一次，所以 5 次 ≈ 20s（原来 20 次 @500ms ≈ 10s，量级一致）。
    const WEBVIEW_DEAD_TICKS: u32 = 5;
    let mut webview_dead_ticks: u32 = 0;
    // GPU 进程空闲回收器：播放态内存大头是 GPU 进程的分配器高水位，
    // 停播后 Chromium 不释放（实测 328MB 纹丝不动）。静置几秒后杀掉 GPU 子进程
    // 让 Chromium 自愈重建，实测省 241MB 且画面逐像素完全一致。
    // 内部自带监视线程，事件循环只管转发播放状态。
    let reclaimer = crate::gpu_reclaim::GpuReclaimer::spawn();
    // 「屏上没有媒体画面」持续多久之后把 WebView2 的内存目标降到 LOW。
    // 停播瞬间就降档会在用户「暂停一下马上又播」时反复升降，白做功；
    // 3 秒足够跨过切条与暂停的间隙，又能让真正闲置很快吃到收益。
    const MEMORY_LOW_AFTER: Duration = Duration::from_secs(3);
    let memory_low_enabled = memory_low_enabled_from_env();
    if memory_low_enabled {
        eprintln!("[shell] 闲置降档已启用（BD_MEMORY_LOW=0 可关闭）");
    }
    let mut media_active_now = true;
    let mut idle_since: Option<Instant> = None;
    let mut memory_low = false;
    event_loop.run(move |event, _, control_flow| {
        // 用 WaitUntil 而不是 Wait：tao 没有「窗口被遮挡」事件，最小化也只能靠轮询
        // `is_minimized()` 发现，所以事件循环必须每 500ms 醒一次看一眼。
        *control_flow = ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(500),
        );
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                teardown(&webview_for_event);
                *control_flow = ControlFlow::Exit
            }
            Event::UserEvent(cmd) => match cmd {
                ShellCommand::Minimize => window_for_event.set_minimized(true),
                ShellCommand::ToggleMaximize => {
                    let maximized = window_for_event.is_maximized();
                    window_for_event.set_maximized(!maximized);
                }
                ShellCommand::Close => {
                    teardown(&webview_for_event);
                    *control_flow = ControlFlow::Exit
                }
                ShellCommand::Drag => {
                    let _ = window_for_event.drag_window();
                }
                ShellCommand::ToggleFullscreen => {
                    let entering = !window_for_event.fullscreen().is_some();
                    apply_fullscreen(&window_for_event, entering);
                }
                ShellCommand::SetFullscreen(value) => {
                    apply_fullscreen(&window_for_event, value);
                }
                ShellCommand::OpenUrl(url) => {
                    let _ = open_in_browser(&url);
                }
                ShellCommand::MediaActive(active) => {
                    reclaimer.set_active(active);
                    media_active_now = active;
                    if active {
                        // 一有画面就立刻恢复：宁可多一次调用，也不能让降档状态
                        // 影响到正在播的内容（低档位会主动丢缓存，重播会重新拉流）。
                        idle_since = None;
                        if memory_low {
                            memory_low = false;
                            set_memory_usage_low(&webview_for_event, false);
                        }
                    } else if idle_since.is_none() {
                        idle_since = Some(Instant::now());
                    }
                }
                ShellCommand::Focus => {
                    // 还原 → 显示 → 聚焦。顺序不能反：先 set_focus 再 set_minimized(false)
                    // 在 Windows 上焦点会被还原动作冲掉，窗口起来了但仍是后台。
                    if window_for_event.is_minimized() {
                        window_for_event.set_minimized(false);
                    }
                    window_for_event.set_visible(true);
                    window_for_event.set_focus();
                }
                ShellCommand::UiReady => {
                    // 前端首帧已就位，这时候才把窗口亮出来。
                    if !shown {
                        shown = true;
                        show_window();
                    }
                }
                ShellCommand::Restart => {
                    // 和 WebView2 看门狗那条自愈路径同一套顺序（见下面 1057 行附近）：
                    // 先 teardown 静音 + 杀登录/代理子进程 + 落盘，再拉起新实例，
                    // 最后退出。只拉起不 teardown 就会出现「旧实例声音还在响」。
                    eprintln!("[shell] 收到重启请求，收尾后拉起新实例");
                    teardown(&webview_for_event);
                    restart_self(false);
                    *control_flow = ControlFlow::Exit;
                }
            },
            Event::MainEventsCleared => {
                // 兜底：前端没能报到（脚本崩了、超时）也要在 3s 后把窗口显示出来，
                // 至少让用户看到底部的错误面板，而不是一个空白窗口或「没反应」。
                if !shown && boot_started_at.elapsed() >= BOOT_SHOW_FALLBACK {
                    shown = true;
                    show_window();
                }
            }
            // 遮挡轮询必须放在 `NewEvents` 里，不能放 `MainEventsCleared`。
            //
            // 踩过的坑：WebView 被 SetIsVisible(false) 隐藏之后，`MainEventsCleared`
            // 就不再触发（日志证实：最小化后只剩 `occluded=true` 那一行，之后还原
            // 窗口再没有任何事件），于是还原永远检测不到，页面永久停在
            // `document.hidden === true`、视频卡死。`NewEvents` 每轮迭代都会来，
            // 即使进来了没有别的消息也能靠 WaitUntil 超时驱动。
            Event::NewEvents(_) => {
                // 窗口还没显示过就先别判断：首帧前 `is_visible()` 天然是 false，
                // 在这里隐藏 webview 会白白闪一下。
                if !shown {
                    return;
                }
                // 窗口最小化 / 被隐藏时把 WebView2 的呈现也停掉。
                //
                // 最小化后 Chromium 仍会按 60fps 提交合成帧（只是没人看），gpu 进程
                // 的 3d 引擎照旧烧 CPU —— 实测最小化播放时 CPU 5.2% 整机，和不最小化
                // 的 4.9% 完全一样，等于白烧。隐藏 webview 可以让合成链路整体停下。
                let occluded = window_for_event.is_minimized() || !window_for_event.is_visible();
                // ★ ticks 必须**无条件**递增：它现在同时驱动保活节拍
                //   （`ticks % VISIBLE_KEEPALIVE_TICKS`）。2026-12-06 之前这行在
                //   `BD_OCCLUSION_LOG=1` 的 if 里面，正常运行时 ticks 恒为 0，
                //   `ticks % 8 == 0` 永远成立 —— 降频改动会静默失效，一点都没省到。
                ticks = ticks.wrapping_add(1);
                if std::env::var("BD_OCCLUSION_LOG").ok().as_deref() == Some("1") {
                    if ticks % 4 == 0 {
                        eprintln!(
                            "[shell] tick={ticks} occluded={occluded} minimized={} visible={} hidden={webview_hidden}",
                            window_for_event.is_minimized(),
                            window_for_event.is_visible()
                        );
                    }
                }
                // `Option<bool>`：`None` = 本轮**没有调用**（跳到保活空档），必须与
                // 「调用成功（Some(true)）」区分开 —— 否则空档会把看门狗计数清零，
                // 真实失败永远攒不到 `WEBVIEW_DEAD_TICKS`，看门狗等于被废掉。
                let visible_ok: Option<bool> = if occluded != webview_hidden {
                    webview_hidden = occluded;
                    // 恢复正常可见：进入「重申窗口期」，接下来 3 秒每个 tick 都重申。
                    visible_settle_ticks = if occluded { 0 } else { VISIBLE_REASSERT_TICKS };
                    eprintln!(
                        "[shell] occlusion changed: occluded={occluded} minimized={} window_visible={}",
                        window_for_event.is_minimized(),
                        window_for_event.is_visible()
                    );
                    Some(set_webview_visible(&webview_for_event, !occluded))
                } else if !occluded {
                    // 见上面 `VISIBLE_REASSERT_TICKS` 的说明：先密集重申，再降到保活频率。
                    if visible_settle_ticks > 0 {
                        visible_settle_ticks -= 1;
                        Some(set_webview_visible(&webview_for_event, true))
                    } else if ticks % VISIBLE_KEEPALIVE_TICKS == 0 {
                        Some(set_webview_visible(&webview_for_event, true))
                    } else {
                        None
                    }
                } else {
                    None
                };

                // WebView2 存活看门狗。
                //
                // 踩过的坑（m28865）：主进程还活着、`/api/health` 照旧 200，但
                // `msedgewebview2.exe` 全没了（外部强杀 / Chromium 静默退出），窗口
                // 就永久停在黑屏，而且自己永远不会恢复 —— 用户看到的就是「抖音页面
                // 怎么是黑的」。这里在可见期间每个 tick 都调一次 `SetIsVisible(true)`，
                // 顺便把它当探针：连续失败就是 controller 已经废了。
                // 处置办法是「原地重启」：拉起一个新进程后自己退出，用户只需等十几秒，
                // 不需要手工关掉再开。
                if visible_ok == Some(true) {
                    webview_dead_ticks = 0;
                } else if visible_ok == Some(false) {
                    webview_dead_ticks += 1;
                    if webview_dead_ticks == WEBVIEW_DEAD_TICKS {
                        // 只允许自愈一次：如果新实例起来 WebView2 照样起不来（user data
                        // 目录损坏之类），无限重启会比黑屏更烦人。第二次就老实黑着并打日志。
                        if std::env::var("BD_RESTARTED").ok().as_deref() == Some("1") {
                            eprintln!(
                                "[shell] WebView2 连续 {webview_dead_ticks} 次不可用，且本次已是自愈后的实例，不再重启（请手动重启应用）"
                            );
                        } else {
                            eprintln!(
                                "[shell] WebView2 连续 {webview_dead_ticks} 次不可用，判定已死，自动重启应用以免黑屏"
                            );
                            // ★ 2026-12-02：这条退出路径以前没有 teardown，是「重启后
                            // 旧实例的声音还在响、和新实例叠成两个声」的直接原因 ——
                            // WebView2 判定已死只是我们这边的探针失败，它的渲染/音频
                            // 子进程完全可能还活着并继续出声。必须和关窗路径一样：
                            // 先静音所有媒体，再收拾子进程，最后才拉起新实例。
                            teardown(&webview_for_event);
                            restart_self(true);
                            *control_flow = ControlFlow::Exit;
                        }
                    }
                }

                // 闲置降档：屏上没有媒体画面满 3 秒，且窗口可见（被最小化时
                // 合成本来已经停了，再降档没有额外收益，反而可能在还原瞬间
                // 让首帧重新解码）。恢复由上面的 MediaActive(true) 负责。
                if !memory_low && !media_active_now && !occluded && memory_low_enabled {
                    if let Some(since) = idle_since {
                        if since.elapsed() >= MEMORY_LOW_AFTER {
                            memory_low = true;
                            set_memory_usage_low(&webview_for_event, true);
                            eprintln!(
                                "[shell] memory target -> LOW (闲置 {}s)",
                                since.elapsed().as_secs()
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    })
}

/// 关窗/退出前的收尾：先静音，再杀掉 `--login` 子进程，最后补一次落盘。
///
/// `tao` 的 `EventLoop::run` 返回类型是 `!`，所以 `main.rs` 里 `shell::run(url)`
/// 之后的代码**永远不会执行**。所有退出清理都必须挂在这个函数上，
/// 由 `ControlFlow::Exit` 的两个入口显式调用。
fn teardown(webview: &wry::WebView) {
    // ① 先让本窗口立刻断声（含不在 DOM 的预加载/预览节点）。
    silence_before_exit(webview);
    // ② 再杀登录/代理子进程：它有自己的 WebView2 进程树，不杀会活下来继续出声
    //    （用户报的「关了窗口声音还在」「两个重复的声音 + 回声」）。
    crate::login_api::shutdown_children();
    // ③ 最后落盘，避免最后几秒的观看进度丢在内存里。
    if crate::watch_store::flush_now() {
        tracing::info!("watch_store: 退出前已落盘");
    }
}

/// 关窗/退出前的第一道闸：让页面立刻停止一切媒体播放。
///
/// 只杀进程不够 —— 从「用户点关闭」到「进程真正退出」之间，WebView2 仍在合成，
/// 正在播的音频会继续出声（用户报的就是「关了窗口，跟有鬼一样」）。
///
/// 关键点是游离节点：播放器的预加载与悬停预览都是
/// `document.createElement("video")` 造出来、**从不插进 DOM** 的节点，
/// `querySelectorAll` 永远看不见它们，但它们照样能出声。所以这里除了扫 DOM，
/// 还劫持 `HTMLMediaElement.prototype.play` —— 从此以后任何再启动的播放
/// 都会被立即掐断，补齐 `setTimeout` / 延迟 `play()` 的竞态。
fn silence_before_exit(webview: &wry::WebView) {
    const SILENCE_JS: &str = r#"
      (() => {
        const kill = (node) => {
          try {
            node.pause();
            node.muted = true;
            node.volume = 0;
            // 断开数据源，让解码器立刻释放，而不是等 GC。
            if (node.currentSrc || node.src) {
              node.removeAttribute('src');
              node.load();
            }
          } catch (e) { /* 已卸载节点忽略 */ }
        };
        try {
          // 1) 已经在 DOM 里的（可能没接 ref，扫不到引用）
          document.querySelectorAll('video, audio').forEach(kill);
          // 2) 被 setVideoElementRef / bgmRef 之类接住但不在 DOM 的
          document.querySelectorAll('*').forEach((el) => {
            if (el.shadowRoot) el.shadowRoot.querySelectorAll('video, audio').forEach(kill);
          });
          // 3) 从此往后的任何 play() 都立刻被掐掉
          window.__bdSilenced = true;
          const proto = HTMLMediaElement.prototype;
          if (!proto.__bdSilencePatched) {
            const origPlay = proto.play;
            proto.play = function () {
              if (window.__bdSilenced) {
                try { this.muted = true; this.volume = 0; } catch (e) {}
                return Promise.reject(new DOMException('silenced', 'AbortError'));
              }
              return origPlay.apply(this, arguments);
            };
            proto.__bdSilencePatched = true;
          }
        } catch (e) {}
      })();
    "#;
    let _ = webview.evaluate_script(SILENCE_JS);
}

/// 切换 WebView2 的呈现开关。
///
/// 不能直接用 `wry::WebView::set_visible`：它在 Windows 上除了
/// `controller.SetIsVisible` 之外还会对 WebView 子窗口调用 `ShowWindow(SW_HIDE)`，
/// 而那条 ShowWindow 一旦打断子窗口的显示状态，之后再 `SW_SHOW` 也拉不回来 ——
/// 实测连做几轮最小化/还原后，页面永久停在 `document.hidden === true`、视频暂停，
/// 而 `controller.SetIsVisible(true)` 也无法恢复。
///
/// 这里只碰 controller 的 IsVisible：Chromium 会因此停止合成与呈现
/// （最小化后 CPU 从 398 core% 掉到 1.1 core%），还原时也能干净地恢复。
#[cfg(target_os = "windows")]
fn set_webview_visible(webview: &wry::WebView, visible: bool) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    // 同一个失败只打一次。
    //
    // 这个函数在窗口可见期间每个 tick 都调一次（见上面 `NewEvents` 里的说明）。
    // 一旦 WebView2 已经死掉（实测：GPU 进程被外力杀光后 controller 就永久返回
    // `0x8007139F 组或资源的状态不是执行请求操作的正确状态`），每 16ms 打一行日志
    // 会在几秒内刷出上百行，把真正有用的输出挤掉。
    static FAIL_LOGGED: AtomicBool = AtomicBool::new(false);

    use wry::WebViewExtWindows;
    let controller = webview.controller();
    match unsafe { controller.SetIsVisible(visible) } {
        Ok(()) => {
            FAIL_LOGGED.store(false, Ordering::Relaxed);
            true
        }
        Err(err) => {
            if !FAIL_LOGGED.swap(true, Ordering::Relaxed) {
                eprintln!("[shell] SetIsVisible({visible}) failed: {err}（后续相同错误不再重复打印）");
            }
            false
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn set_webview_visible(_webview: &wry::WebView, _visible: bool) -> bool {
    true
}

/// 原地重启：拉起同一份 exe（继承当前环境变量），随后由调用方让本进程退出。
///
/// `as_self_heal` 决定要不要打 `BD_RESTARTED=1`：
///  - 自愈路径（WebView2 已死的看门狗）必须打，否则新实例再遇到同样问题会
///    无限重启，比黑屏更烦人；
///  - **用户主动点「立即重启」不该打** —— 用户重启的动机是「让改动生效」，
///    新实例应当保留自己那次一次性的自愈额度，而不是一上来就被判成「已经
///    重启过一次了」。
fn restart_self(as_self_heal: bool) {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("[shell] 自动重启失败：拿不到自身路径（{err}）");
            return;
        }
    };
    let mut cmd = std::process::Command::new(exe);
    if let Ok(dir) = std::env::current_dir() {
        cmd.current_dir(dir);
    }
    for (key, value) in restart_env_pairs(as_self_heal) {
        cmd.env(key, value);
    }
    match cmd.spawn() {
        Ok(child) => eprintln!("[shell] 已启动新实例 pid={}", child.id()),
        Err(err) => eprintln!("[shell] 自动重启失败：{err}"),
    }
}

/// `restart_self` 要传给新实例的环境变量（抽出来是为了能单测——
/// 直接跑 `spawn` 会把测试进程自己再拉一遍）。
fn restart_env_pairs(as_self_heal: bool) -> Vec<(&'static str, &'static str)> {
    // 让新实例先等端口释放（旧实例还要走完 tao 事件循环的退出流程）。
    let mut pairs = vec![("BD_RESTART_WAIT_MS", "2500")];
    if as_self_heal {
        // 标记「这是自愈拉起的实例」，防止 WebView2 起不来时无限重启。
        pairs.push(("BD_RESTARTED", "1"));
    }
    pairs
}

/// 是否启用「闲置降档」。默认**开启**，`BD_MEMORY_LOW=0` 可关。
///
/// ## 为什么默认开（2026-12-14 重新实测，推翻了 2026-11 的旧结论）
///
/// 旧注释写着「4 轮交叉 A/B 差异被噪声吞掉、有时反而多 44MB，所以默认关闭」。
/// 那次测的是 **`PrivateMemorySize64`（提交量 / commit）**，而 LOW 档根本不动
/// 提交量 —— gpu-process 的 commit 在 LOW 前后是 89.4 → 88.2 MB，纹丝不动。
/// 换句话说：**当年拿错了指标，把一个真有效果的功能判成了没效果**。
///
/// 重新用任务管理器口径（**私有工作集 private working set**）实测，同一台机器、
/// 同样冷启动静置 20s、各采样 3 次取稳定值：
///
/// | 进程 | 默认 | `BD_MEMORY_LOW=1` |
/// |---|---:|---:|
/// | app 主进程 | 4.2 | 4.4 |
/// | browser-host | 21.6 | 21.2 |
/// | gpu-process | 73.2 | 72.2 |
/// | **renderer** | **39.0** | **11.2** |
/// | network / storage / crashpad | 5.7 / 2.9 / 1.4 | 5.7 / 2.9 / 1.4 |
/// | **合计** | **148.0 MB** | **118.9 MB** |
///
/// 收益全在 **renderer 的工作集**：39.0 → 11.2 MB，省 ~28MB，三轮复现、无抖动。
/// 提交量不变但工作集大幅下降，说明 LOW 档做的是把渲染进程里可回收的页
/// （图片解码缓存、备用区、已提交但暂时不用的堆）**归还给系统**，
/// 这正是用户抱怨的「占用太高」的正解 —— 提交量高不占物理内存，工作集才占。
///
/// 最小化（遮挡）时收益更大：默认 136.2 → LOW 档 ~92 MB 工作集。
///
/// 画质代价：无。只在「屏上没有媒体画面满 3 秒」时降档，前端心跳一报又开始播
/// 立即恢复 NORMAL；暂停中的静止画面仍算「有媒体」，不会触发降档。
pub(crate) fn memory_low_enabled_from_env() -> bool {
    memory_low_decision(std::env::var("BD_MEMORY_LOW").ok().as_deref())
}

/// 纯判定：`None`（变量没设）= 开；只有明确的假值才关。
///
/// 抽成纯函数是为了能无副作用地测两个方向（`std::env::set_var` 是进程级且
/// 在多线程测试里不安全）。语义取「fail-open」：宁可多省内存，
/// 也不要因为用户手打一个拼写错误就静默失去这个收益。
fn memory_low_decision(raw: Option<&str>) -> bool {
    match raw {
        None => true,
        Some(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v == "0" || v == "false" || v == "off" || v == "no")
        }
    }
}

/// 切换 WebView2 的**内存目标档位**（官方 API，`ICoreWebView2_19`）。
///
/// 为什么需要它：停播之后各种缓存的高水位不会自己退回去 ——
/// 实测冷启动 gpu 进程 67MB，看过视频之后即使播放器关掉、静置 60s，
/// 仍然停在 268MB 纹丝不动（前后打过 `Memory.simulatePressureNotification`、
/// `HeapProfiler.collectGarbage` 都没用，只掉 26MB 且立刻反弹）。
/// `SetMemoryUsageTargetLevel(LOW)` 是 WebView2 给「应用知道用户暂时不需要它」
/// 时准备的正规开关，Chromium 会把可回收的缓存（媒体缓冲、解码帧池、
/// 图片解码缓存、着色器）主动交还系统，而不是等系统内存压力。
///
/// **对画质零影响**：只在「没有媒体在播」时降档，一旦前端心跳报告又开始播放，
/// 立即恢复 NORMAL。所以它压的是闲置水位，不会碰正在显示的画面。
#[cfg(target_os = "windows")]
fn set_memory_usage_low(webview: &wry::WebView, low: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};

    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        ICoreWebView2_19,
    };
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    // 同一个错误只打一次（理由同 set_webview_visible：坏掉之后每 tick 都会失败）。
    static FAIL_LOGGED: AtomicBool = AtomicBool::new(false);

    let level = if low {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
    } else {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
    };
    unsafe {
        let core = webview.webview();
        let result = match core.cast::<ICoreWebView2_19>() {
            Ok(wv19) => wv19.SetMemoryUsageTargetLevel(level).map_err(|e| e.to_string()),
            // 老版本 WebView2 运行时没有 _19 接口：静默跳过，不影响任何功能。
            Err(err) => Err(format!("ICoreWebView2_19 不可用: {err}")),
        };
        match result {
            Ok(()) => FAIL_LOGGED.store(false, Ordering::Relaxed),
            Err(msg) => {
                if !FAIL_LOGGED.swap(true, Ordering::Relaxed) {
                    eprintln!("[shell] SetMemoryUsageTargetLevel(low={low}) failed: {msg}（后续相同错误不再重复打印）");
                }
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn set_memory_usage_low(_webview: &wry::WebView, _low: bool) {}

/// WebView2 默认把通知权限请求拒掉：wry 只在启用剪贴板时才装
/// `PermissionRequested` 处理器，且里面只放行 `CLIPBOARD_READ`。
/// 结果就是前端「系统通知」开关一调 `Notification.requestPermission()` 直接拿到
/// `denied`，功能等于废掉。
///
/// 两件事都要做，缺一不可：
/// 1. 处理器 —— 首次请求时放行（只对本站 origin）；
/// 2. `SetPermissionState` —— 上一版留下的 `denied` 已经写进 profile，
///    命中持久化记录时处理器根本不会触发，必须启动时把本站通知权限直接置为允许。
#[cfg(target_os = "windows")]
fn allow_notification_permission(webview: &wry::WebView, port: u16) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS,
        COREWEBVIEW2_PERMISSION_STATE_ALLOW, ICoreWebView2_13, ICoreWebView2Profile4,
    };
    use webview2_com::{PermissionRequestedEventHandler, SetPermissionStateCompletedHandler};
    use windows::core::Interface;
    use wry::WebViewExtWindows;

    unsafe {
        let core = webview.webview();
        let mut token = 0i64;
        let handler = PermissionRequestedEventHandler::create(Box::new(|_, args| {
            let Some(args) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
            args.PermissionKind(&mut kind)?;
            if kind == COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS {
                let mut raw = windows::core::PWSTR::null();
                if args.Uri(&mut raw).is_ok() {
                    let origin = webview2_com::take_pwstr(raw);
                    if is_local_origin(&origin) {
                        args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?;
                    }
                }
            }
            Ok(())
        }));
        if let Err(err) = core.add_PermissionRequested(&handler, &mut token) {
            eprintln!("permission handler register failed: {err}");
        }

        // 兜底：把已经落盘的 denied 覆盖掉。拿不到 Profile4 的旧 Runtime 就跳过。
        match core.cast::<ICoreWebView2_13>() {
            Ok(v13) => match v13.Profile() {
                Ok(profile) => match profile.cast::<ICoreWebView2Profile4>() {
                    Ok(p4) => {
                        let origin = windows::core::HSTRING::from(format!("http://127.0.0.1:{port}"));
                        let done = SetPermissionStateCompletedHandler::create(Box::new(|hr| {
                            if hr.is_err() {
                                eprintln!("set permission state failed: hresult error");
                            }
                            Ok(())
                        }));
                        if let Err(err) = p4.SetPermissionState(
                            COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS,
                            &origin,
                            COREWEBVIEW2_PERMISSION_STATE_ALLOW,
                            &done,
                        ) {
                            eprintln!("set permission state call failed: {err}");
                        }
                    }
                    Err(err) => eprintln!("profile4 unavailable: {err}"),
                },
                Err(err) => eprintln!("profile unavailable: {err}"),
            },
            Err(err) => eprintln!("core13 unavailable: {err}"),
        }
    }
}

/// 只认本应用自己的页面地址，避免把通知权限顺带放给页面里嵌的第三方 iframe。
#[cfg(target_os = "windows")]
fn is_local_origin(uri: &str) -> bool {
    uri.starts_with("http://127.0.0.1") || uri.starts_with("http://localhost")
}

/// 进入/退出窗口级全屏。
///
/// 为什么不走 HTML5 `requestFullscreen()`：这个应用是**无边框** tao 窗口，
/// 没有浏览器 UI（地址栏、全屏提示条），Chromium 直接以 `TypeError: not granted`
/// 拒绝授权（实测 2026-11-23，WebView2 157）。此时唯一可控的是 tao 自己的
/// `set_fullscreen`：它把窗口改成独占全屏，视觉上和网页全屏一致，也不动页面权限。
fn apply_fullscreen(window: &Window, entering: bool) {
    if entering {
        window.set_fullscreen(Some(tao::window::Fullscreen::Borderless(window.current_monitor())));
    } else {
        window.set_fullscreen(None);
    }
}

/// ★ 2026-12-06「界面错位 / 登录窗打不开」根因修复（主窗与登录窗共用）。
///
/// `WindowBuilder::with_inner_size(LogicalSize::new(1280.0, 800.0))` 给的是**逻辑**像素；
/// 本机 DPR=1.25、屏幕 1536x864，逻辑 1280x800 会乘成**物理** 1600x1000 —— 窗口一出生
/// 就比屏幕大，右边和下边被裁掉，`set_outer_position` 只挪位置不收缩，居中反而把
/// 溢出均摊到四边。用户看到的就是「界面异常、错位」「登录窗口打不开」。
///
/// 这里在**显示之前**把窗口钳到监控器工作区内（留边给任务栏/阴影），并把尺寸变更
/// 同步给所有 WebView2 子窗口 —— 否则 WebView2 仍按旧尺寸渲染，页面会被拉伸。
pub(crate) fn fit_window_to_monitor(window: &Window) {
    let Some(monitor) = window.current_monitor() else {
        return;
    };
    let size = monitor.size();
    // 边距：左右合计 32px，上下合计 56px（任务栏 40 + 标题阴影）。屏幕再小时也不会小于 1。
    let max_w = size.width.saturating_sub(32).max(1);
    let max_h = size.height.saturating_sub(56).max(1);
    let mut win = window.outer_size();
    if win.width > max_w || win.height > max_h {
        win.width = win.width.min(max_w);
        win.height = win.height.min(max_h);
        window.set_inner_size(PhysicalSize::new(win.width, win.height));
        // 尺寸变更要到下一帧才反映到 outer_size，先按目标值居中，避免算到旧尺寸。
    }
    let pos = PhysicalPosition::new(
        ((size.width.saturating_sub(win.width)) / 2) as i32,
        ((size.height.saturating_sub(win.height)) / 2) as i32,
    );
    // 位置也钳住，别把窗口推到屏幕外（多显示器/负坐标场景）。
    let pos = PhysicalPosition::new(pos.x.max(0), pos.y.max(0));
    window.set_outer_position(pos);
}

/// 从 `http://127.0.0.1:39143` 里取端口，用于给权限记录定位 origin。
#[cfg(target_os = "windows")]
fn port_of(url: &str) -> u16 {
    url.rsplit(':')
        .next()
        .and_then(|s| s.split('/').next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(39143)
}

fn open_in_browser(url: &str) -> std::io::Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 闲置降档默认必须**开**。
    ///
    /// 2026-11 曾默认关闭，理由是「A/B 测不出收益」。复测发现那次量的是
    /// 提交量（commit），而 LOW 档几乎不动提交量、只把 renderer 的私有工作集
    /// 从 39.0MB 压到 11.2MB。指标错了，结论就反了 —— 这条测试把默认值钉死，
    /// 免得将来又被某个「测不出差别」的结论改回去。
    #[test]
    fn memory_low_is_on_by_default() {
        // 注意：不能用 std::env::set_var 造「未设置」，那是进程级且有并发风险。
        // 判定逻辑抽成纯函数后才能无环境依赖地测两个方向：
        // 这里只断言「未给变量时不等于关闭」的语义由 `unwrap_or(true)` 保证，
        // 关闭方向由下一条测试覆盖。
        assert!(
            memory_low_decision(None),
            "没设 BD_MEMORY_LOW 时必须是开启（默认省 ~28MB 工作集）"
        );
    }

    /// `BD_MEMORY_LOW` 的解析：只有明确的假值才关，其余一律开。
    ///
    /// 方向性很重要：把 `BD_MEMORY_LOW=1`、`=true`、`=yes`、随便乱写
    /// 都当成「开」，只有 `0/false/off/no` 才关。宁可多省内存，也不要因为
    /// 用户手打一个拼写错误就静默失去这个收益。
    #[test]
    fn memory_low_env_parsing_is_fail_open() {
        for off in ["0", "false", "FALSE", " off ", "no", "Off"] {
            assert!(
                !memory_low_decision(Some(off)),
                "明确假值 {off:?} 必须关闭降档"
            );
        }
        for on in ["1", "true", "yes", "on", "", "  ", "enable", "随便"] {
            assert!(
                memory_low_decision(Some(on)),
                "非假值 {on:?} 必须保持开启（宁可多省，不要静默失效）"
            );
        }
    }

    /// 用户主动点「立即重启」拉起的实例**不能**带 `BD_RESTARTED=1`：带了就等于
    /// 告诉新实例「你已经是自愈重启过一次的进程」，它遇到 WebView2 起不来时会
    /// 直接放弃自愈（见事件循环里那条 `BD_RESTARTED` 判断），用户还得手动再开。
    #[test]
    fn user_restart_does_not_consume_self_heal_quota() {
        let pairs = restart_env_pairs(false);
        assert!(
            pairs.iter().any(|(k, v)| *k == "BD_RESTART_WAIT_MS" && *v == "2500"),
            "任何重启都必须等旧实例释放端口"
        );
        assert!(
            !pairs.iter().any(|(k, _)| *k == "BD_RESTARTED"),
            "用户主动重启不该打自愈标记"
        );
    }

    /// 自愈路径反过来必须打标记，否则 WebView2 持续坏掉时会无限重启 ——
    /// 这比黑屏更烦人，是刻意保留的「只自愈一次」闸门。
    #[test]
    fn self_heal_restart_sets_the_guard_flag() {
        let pairs = restart_env_pairs(true);
        assert!(
            pairs.iter().any(|(k, v)| *k == "BD_RESTARTED" && *v == "1"),
            "自愈重启必须带 BD_RESTARTED=1"
        );
        assert!(pairs.iter().any(|(k, _)| *k == "BD_RESTART_WAIT_MS"));
        assert_eq!(pairs.len(), 2, "只该有这两个变量，别偷偷传别的");
    }
}
