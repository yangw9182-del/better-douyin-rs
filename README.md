# better-douyin（Rust 版）

用 Rust 重写的 better-douyin：axum 本地服务 + WebView2 桌面窗口，替代原来的 Python + pywebview 方案。

## 运行

双击 `启动.cmd`（首次若没有 release 构建会自动编译）。或手动：

```bat
cargo build --release
copy target\release\better-douyin-rs.exe .
better-douyin-rs.exe
```

只起服务不开窗口（用外部浏览器访问）：

```bat
better-douyin-rs.exe --headless
:: http://127.0.0.1:39143
```

环境变量：

| 变量 | 默认 | 说明 |
| --- | --- | --- |
| `PORT` | 39143 | 本地服务端口 |
| `BD_WEBVIEW2_FLAGS` | `--renderer-process-limit=1 --disable-features=CalculateNativeWinOcclusion` | 追加给 WebView2 的 Chromium 参数（省内存） |

## 界面（1:1 对齐抖音网页版）

- **左侧边栏**：按「发现 / 我的 / 消息与设置」三组分栏，每项右侧带快捷键角标（`H R S F / U C L D / N P`）；可收起为 72px 图标栏。
- **顶部栏**：中间是搜索框（Enter 直接搜索并跳转搜索页），右侧依次是消息铃铛（未读红点）、我的头像（点击进自己的主页）、账号菜单（展开可看账号状态 / 我的主页 / 账号与设置 / 切换退出）。
- **点头像进主页**：顶部头像 → 自己的主页；视频卡片封面上的作者小头像 → 该作者主页（不会顺带打开播放器）；播放器右侧竖排栏顶部的作者大头像 → 作者主页。
- **单字母快捷键**：焦点不在输入框/下拉框时，按下面这些键直接切页。

| 键 | 页面 | 键 | 页面 |
| --- | --- | --- | --- |
| `H` | 精选 | `C` | 我的收藏 |
| `R` | 推荐 | `L` | 我的喜欢 |
| `S` | 搜索 | `D` | 我的下载 |
| `F` | 朋友 | `N` | 消息 |
| `U` | 我的主页 | `P` | 设置 |

组合键仍保留：`Ctrl/⌘+K` 搜索、`Ctrl/⌘+L` 解析链接、`Ctrl/⌘+,` 设置、`Ctrl/⌘+J` 底部栏、`Esc` 关浮层。

## 播放界面

对齐抖音网页版：

- 右侧常驻评论区（不再悬浮/悬停弹出），视频区自动让出 380px。
- 右侧竖排操作栏：评论数、点赞、收藏，附实时计数。
- 弹幕飘屏：进入视频自动拉取并播放，控制条「弹幕」按钮可开关，状态记忆在 localStorage（`player_danmaku_enabled`）。
- 弹幕目前只读：抖音的发送弹幕接口未对外开放（`/aweme/v1/web/danmaku/publish` 返回 `url doesn't match`）。

## 配置文件

首次运行在 exe 同级生成 `config.json`，包含 Cookie、账号列表、下载目录等。
WebView2 缓存目录为同级 `webview2_data/`（持久化，重复启动复用缓存）。

## Android 版

同一套 Rust 后端编成 `cdylib`（`libbetter_douyin.so`），在 App 进程内起 axum 服务监听 `127.0.0.1:39143`，
Java 侧只做一层系统 WebView 壳，加载同一个前端 `web/` 产物。

- 工程在 `android/`，**不依赖 Gradle/AGP**：`aapt2 link` 出 APK、`javac` + `d8` 出 dex、`zipalign` + `apksigner` 签名。
- 打包脚本 `android/build-apk.sh`：交叉编译 Rust（`arm64-v8a` / `armeabi-v7a` / `x86_64`）+ 复制 `web/` 到 assets + 逐 ABI 产包。
- 构建全部由 GitHub Actions 完成（`.github/workflows/android.yml`），本地只做 `cargo check`。
- 首次启动会把 APK 内的 `assets/web` 解压到 `filesDir/web`（按文件大小判断是否重解压），`config.json` 落在 `filesDir/`，下载目录取 `Android/data/<包名>/files/douyin_download`。
- 权限只需要 `INTERNET`；本地服务走明文 http，故 manifest 开了 `usesCleartextTraffic`。

与桌面版的差异（`page_proxy` 依赖本机 Edge 的 CDP 9233 端口，Android 上不存在）：

- 可用：浏览/搜索/视频详情解析、下载、弹幕与评论读取、B 站相关接口（`sign.rs` 里的 a_bogus 是纯 Rust 实现，不依赖浏览器）。
- 不可用：点赞/收藏/关注/评论发布/私信/直播代打这类需要真实页面上下文的写操作，调用会直接返回错误。
- 登录：桌面版弹 wry 登录窗（浏览器 Cookie 落地），Android 改为在「设置」里粘贴 Cookie。

## 与 Python 版的关系

- 前端仍用同一套 React 构建产物（`web/`），接口契约保持 `/api/*` 一致。
- 后端从 Flask 换为 axum：媒体代理走流式转发，冷请求首字节从 2.35s 降到 0.10s。
- 桌面壳从 pywebview 换为 wry/tao，注入同名 `window.pywebview.api`，前端无需改动。

## 资源占用（实测，Windows 11 / WebView2）

| 场景 | Python 版 | Rust 版 |
| --- | --- | --- |
| 闲置 | ws 544 MB / priv 268 MB | ws 389 MB / priv 182 MB |
| 播放 | ws 747 MB / priv 680 MB | ws 652 MB / priv 391 MB |
| 播放 + 评论 + 弹幕 | — | ws 757 MB / priv 499 MB |

省在哪：宿主进程从 105 MB 降到 27 MB；前端已去掉三处 `infinite` 循环动画（实测空闲 CPU 从 76% 降到 17%）；进度条预览用的隐藏 `<video preload="auto">` 改为悬停才挂载（原来会把整条视频缓冲进内存）。

## 已知限制

- 搜索用户 / 用户作品 / 视频详情 / 点赞 / 收藏 这些接口需要抖音侧完成滑块验证，账号被风控时会返回 `need_verify`，需在浏览器登录态里过验证或换 Cookie。
- 不支持发送弹幕（接口未开放）。
- 许可证沿用上游 PolyForm Noncommercial 1.0.0，仅限非商业用途。

## 边界

本项目仅用于个人学习研究，请遵守抖音用户协议与当地法律。不提供任何绕过付费/版权保护的功能。
