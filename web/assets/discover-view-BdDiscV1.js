/**
 * 发现视图（热搜 / 搜索 / 精选 / 关注流 / 朋友 / 稍后再看 / 达人）。
 *
 * ## 为什么是手写、未压缩的模块
 *
 * 同 `live-view-BdLiveV1.js`：前端源码树在另一个仓库（`better-douyin-py/frontend`），
 * 那边的 `check-api-surface` 会逐函数比对两边 `tauri.ts` 的导出，往那边加接口会把
 * 一致性检查弄红；而 `web/assets` 已经有「手工补丁 + 手写模块」这套既有机制，多一个
 * 手写模块是一致的做法 —— 只要 `tools/frontend_patch.py` 的 EXTRA_FILES 把它复制过去。
 *
 * ## 为什么需要这个视图
 *
 * 后端陆续搬进来的读接口现在**一个前端消费方都没有**（接口通了但界面上点不到）：
 *
 *   `/api/hot_search`   `/api/suggest`        `/api/search_general`
 *   `/api/picks`        `/api/picks_tabs`     `/api/follow_feed`
 *   `/api/friend_feed`  `/api/watch_later`    `/api/following`
 *   `/api/followers`    `/api/unread`
 *
 * 侧边栏「发现」入口（快捷键 E）就是这个消费方。每个 tab 只调它自己那几个接口，
 * 切 tab 时各自保留已加载的内容，不会互相清空。
 *
 * ## 第二个平台：B 站（`tab === "bili"`）
 *
 * 参考项目 `MyDouyin` 是多平台的，Rust 这边已经把 B 站的读接口搬进 `src/bili.rs`
 * （纯 HTTP + WBI 签名，没有 WebView、没有 CDP）。这个 tab 就是那些接口的消费方：
 *
 *   `/api/bili/status`  `/api/bili/qr_generate`  `/api/bili/qr_poll`
 *   `/api/bili/recommend`  `/api/bili/popular`  `/api/bili/space_videos`
 *   `/api/bili/search`  `/api/bili/suggest`  `/api/bili/hot_search`  `/api/bili/ranking`
 *   `/api/bili/preview`  `/api/bili/tags`  `/api/bili/chapters`
 *     （播放页的进度条预览帧、标签、章节看点刻度）
 *   `/api/bili/interact_state`  `/api/bili/like|coin|fav|follow`  `/api/bili/dm_send`
 *     （后四个是**写接口**，只在用户点击时发，不发探测请求）
 *   `/api/bili/pgc_timeline`  `/api/bili/pgc_season`  `/api/bili/pgc_playurl`
 *     （番剧/影视：另一套 PGC API，回包是 `result` 不是 `data`，后端已归一）
 *   `/api/bili/fav_folders`（带 `up_mid` 看别人的公开夹） `/api/bili/fav_resources`
 *   `/api/bili/reply_replies`（楼中楼） `/api/bili/user_card`（UP 名片）
 *     （这四条都是**只读**且访客可打，实测 2026-12-14）
 *
 * 三处刻意的取舍：
 *   · 登录走 passport 扫码（后端直接把二维码渲成 SVG data URI），不是抖音那套
 *     WebView 采 Cookie —— B 站不需要页面上下文；
 *   · 未登录也能用（访客 buvid），空间完整投稿被风控时后端降级到「置顶 + 合集」，
 *     回包带 `degraded`，这里必须把提示显示出来，不能假装那就是全部；
 *   · 播放走**内置播放页**（`BiliPlayer`）：后端 `playurl` 取**渐进式 MP4**
 *     （访客 720P / 登录 1080P），一个 `<video src>` 就能播；DASH 要靠 MSE 自己
 *     拼 init + media 分片，WebView2 里没有能省的前提，所以不走。内置播不了时
 *     播放页里有「在浏览器打开」兜底（`openExternal`）。
 *
 * ## 复用了什么（全部来自 `./index-B4PgFG0T.js` 的导出）
 *
 *   · `F`  = 播放器浮层（`tr`，内部懒加载 FullscreenPlayer；props 与 feed 一致）
 *   · `m`  = `le()` 媒体地址包装（封面/头像必须走 `/api/media/proxy`，否则 CDN 拒 Referer）
 *   · `g`  = 用户 store（`openUser(profile, {intent})` 直接开主页）
 *   · `h`  = 应用 store（`setView`）
 *   · `y`  = 日志 store（`addLog`）
 *   · `aR` = 验证对话框（`need_verify` 时弹滑块验证窗，成功后自动重试）
 *
 * 这里刻意**不** import `vendor-icons`：图标少一个多一个都会让这份手写模块和
 * 上游 chunk 的耦合变深，而文字/圆点已经够用。
 */
import { r as React } from "./vendor-react-Df0kArD0.js";
import {
  F as PlayerOverlay,
  m as mediaUrl,
  g as useUserStore,
  h as useAppStore,
  y as useLogStore,
  aR as showVerifyDialog,
} from "./index-B4PgFG0T.js";

const h = React.createElement;
const { useCallback, useEffect, useMemo, useRef, useState } = React;

/* ────────────────────────────── 网络 ────────────────────────────── */

async function postJson(path, body) {
  const response = await fetch(path, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body || {}),
  });
  return parse(path, response);
}

async function getJson(path) {
  const response = await fetch(path, { credentials: "same-origin" });
  return parse(path, response);
}

async function parse(path, response) {
  const text = await response.text();
  let data = {};
  try {
    data = text ? JSON.parse(text) : {};
  } catch {
    throw new Error(`${path} 返回的不是 JSON: ${text.slice(0, 120)}`);
  }
  if (!response.ok || data.success === false) {
    const error = new Error(data.message || `${response.status} ${response.statusText}`);
    error.payload = data;
    throw error;
  }
  return data;
}

/* ────────────────────────────── 小工具 ────────────────────────────── */

/** 抖音的计数都是「万/亿」口径；上游偶尔给本地化字符串，那就原样显示。 */
function formatCount(value) {
  const text = String(value == null ? "" : value).trim();
  if (!text) return "";
  if (!/^\d+$/.test(text)) return text;
  const n = Number(text);
  if (!Number.isFinite(n)) return text;
  if (n >= 100000000) return `${(n / 100000000).toFixed(1)}亿`;
  if (n >= 10000) return `${(n / 10000).toFixed(1)}万`;
  return String(n);
}

function relTime(seconds) {
  const n = Number(seconds);
  if (!Number.isFinite(n) || n <= 0) return "";
  const diff = Date.now() - n * 1000;
  if (diff < 0) return "";
  if (diff < 60000) return "刚刚";
  if (diff < 3600000) return `${Math.floor(diff / 60000)} 分钟前`;
  if (diff < 86400000) return `${Math.floor(diff / 3600000)} 小时前`;
  if (diff < 7 * 86400000) return `${Math.floor(diff / 86400000)} 天前`;
  const date = new Date(n * 1000);
  return `${date.getMonth() + 1}月${date.getDate()}日`;
}

/**
 * 下载 payload：与 index chunk 里的 `Ls()` 同形。
 *
 * `/api/download_single_video` 的 `pick_media_url_for_quality` 只读
 * `media_urls` / `video.play_addr`，所以把列表项原样带过去就够了 ——
 * 之前 feed 视图走的是内部 `Ls()`，那是未导出的模块内函数，这里照抄一份。
 */
function downloadPayload(video) {
  const item = video || {};
  const author = item.author || {};
  const mediaUrls = Array.isArray(item.media_urls) ? item.media_urls : [];
  const videoNode = item.video || {};
  return {
    aweme_id: item.aweme_id,
    desc: item.desc || "",
    create_time: item.create_time || 0,
    author,
    author_name: author.nickname || "未知作者",
    video: videoNode,
    cover_url: item.cover_url || videoNode.cover || "",
    media_type: item.media_type || "video",
    raw_media_type: item.raw_media_type || item.media_type || "video",
    media_urls: mediaUrls,
  };
}

/** 直播间卡片（社交流里会夹）与普通作品（有 aweme_id）分开。 */
function splitItems(list) {
  const videos = [];
  const rooms = [];
  for (const item of Array.isArray(list) ? list : []) {
    if (!item || typeof item !== "object") continue;
    if (item.web_rid && !item.aweme_id) rooms.push(item);
    else if (item.aweme_id) videos.push(item);
  }
  return { videos, rooms };
}

/* ────────────────────────────── 样式 ────────────────────────────── */

// 全部走主题变量（`--color-*`），深色/浅色自动跟随。
const S = {
  page: { padding: "24px" },
  head: { display: "flex", alignItems: "center", gap: "10px", marginBottom: "14px", flexWrap: "wrap" },
  title: { fontSize: "1.02rem", fontWeight: 700, color: "var(--color-text)", marginRight: "auto" },
  tabs: { display: "flex", gap: "6px", flexWrap: "wrap", marginBottom: "16px" },
  tab: {
    height: "32px",
    padding: "0 12px",
    borderRadius: "999px",
    border: "1px solid var(--color-border)",
    background: "transparent",
    color: "var(--color-text-secondary)",
    fontSize: "0.8rem",
    fontWeight: 600,
    cursor: "pointer",
  },
  tabActive: {
    background: "var(--color-accent)",
    borderColor: "var(--color-accent)",
    color: "#fff",
  },
  chip: {
    display: "inline-flex",
    alignItems: "center",
    gap: "6px",
    height: "28px",
    padding: "0 10px",
    borderRadius: "999px",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-raised)",
    color: "var(--color-text-secondary)",
    fontSize: "0.74rem",
    fontWeight: 600,
  },
  input: {
    flex: "1 1 240px",
    minWidth: "160px",
    height: "38px",
    padding: "0 12px",
    borderRadius: "10px",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-raised)",
    color: "var(--color-text)",
    fontSize: "0.85rem",
    outline: "none",
  },
  button: {
    height: "38px",
    padding: "0 16px",
    borderRadius: "10px",
    border: "none",
    background: "var(--color-accent)",
    color: "#fff",
    fontSize: "0.85rem",
    fontWeight: 700,
    cursor: "pointer",
  },
  buttonGhost: {
    height: "32px",
    padding: "0 12px",
    borderRadius: "9px",
    border: "1px solid var(--color-border)",
    background: "transparent",
    color: "var(--color-text-secondary)",
    fontSize: "0.78rem",
    fontWeight: 600,
    cursor: "pointer",
  },
  buttonSmall: {
    height: "26px",
    padding: "0 10px",
    borderRadius: "8px",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-raised)",
    color: "var(--color-text-secondary)",
    fontSize: "0.72rem",
    fontWeight: 600,
    cursor: "pointer",
  },
  grid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fill, minmax(190px, 1fr))",
    gap: "14px",
  },
  card: {
    borderRadius: "var(--radius-md)",
    overflow: "hidden",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-solid)",
    cursor: "pointer",
    display: "flex",
    flexDirection: "column",
  },
  cover: { position: "relative", aspectRatio: "3 / 4", background: "var(--color-surface-raised)" },
  coverImg: { width: "100%", height: "100%", objectFit: "cover", display: "block" },
  badge: {
    position: "absolute",
    left: "8px",
    top: "8px",
    padding: "1px 7px",
    borderRadius: "999px",
    background: "rgba(0,0,0,0.6)",
    color: "#fff",
    fontSize: "0.66rem",
    fontWeight: 700,
  },
  liveBadge: {
    position: "absolute",
    left: "8px",
    top: "8px",
    padding: "2px 8px",
    borderRadius: "999px",
    background: "rgba(220, 38, 38, 0.92)",
    color: "#fff",
    fontSize: "0.66rem",
    fontWeight: 700,
  },
  cardBody: { padding: "8px 10px 10px", display: "flex", flexDirection: "column", gap: "5px" },
  cardTitle: {
    fontSize: "0.79rem",
    fontWeight: 600,
    color: "var(--color-text)",
    lineHeight: 1.35,
    display: "-webkit-box",
    WebkitLineClamp: 2,
    WebkitBoxOrient: "vertical",
    overflow: "hidden",
  },
  cardMeta: {
    display: "flex",
    alignItems: "center",
    gap: "6px",
    fontSize: "0.7rem",
    color: "var(--color-text-muted)",
  },
  avatar: { width: "16px", height: "16px", borderRadius: "999px", objectFit: "cover" },
  hotRow: {
    display: "flex",
    alignItems: "center",
    gap: "10px",
    padding: "9px 12px",
    borderRadius: "10px",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-solid)",
    cursor: "pointer",
  },
  hotIndex: {
    width: "22px",
    textAlign: "center",
    fontSize: "0.78rem",
    fontWeight: 800,
    color: "var(--color-text-muted)",
    fontVariantNumeric: "tabular-nums",
  },
  hotWord: { flex: "1 1 auto", minWidth: 0, fontSize: "0.85rem", fontWeight: 600, color: "var(--color-text)" },
  hotValue: { fontSize: "0.72rem", color: "var(--color-text-muted)", fontVariantNumeric: "tabular-nums" },
  hotList: { display: "flex", flexDirection: "column", gap: "8px" },
  userRow: {
    display: "flex",
    alignItems: "center",
    gap: "10px",
    padding: "9px 12px",
    borderRadius: "10px",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-solid)",
  },
  userAvatar: { width: "38px", height: "38px", borderRadius: "999px", objectFit: "cover", flex: "0 0 38px" },
  suggestBox: {
    marginTop: "-8px",
    marginBottom: "12px",
    display: "flex",
    flexWrap: "wrap",
    gap: "6px",
  },
  suggestChip: {
    padding: "4px 10px",
    borderRadius: "999px",
    border: "1px dashed var(--color-border)",
    background: "transparent",
    color: "var(--color-text-secondary)",
    fontSize: "0.75rem",
    cursor: "pointer",
  },
  error: { marginBottom: "12px", fontSize: "0.78rem", color: "var(--color-danger, #e5484d)" },
  hint: { fontSize: "0.78rem", color: "var(--color-text-muted)", padding: "16px 0" },
  footer: { display: "flex", justifyContent: "center", marginTop: "16px" },
  /* ── B 站播放页 ── */
  stage: { display: "flex", gap: "16px", alignItems: "flex-start", flexWrap: "wrap" },
  playerCol: { flex: "1 1 560px", minWidth: "320px", display: "flex", flexDirection: "column", gap: "10px" },
  playerBox: {
    position: "relative",
    borderRadius: "var(--radius-md)",
    overflow: "hidden",
    background: "#000",
  },
  video: { width: "100%", display: "block", aspectRatio: "16 / 9", background: "#000" },
  dmLayer: { position: "absolute", inset: 0, pointerEvents: "none", overflow: "hidden" },
  sideCol: { flex: "0 0 360px", minWidth: "280px", display: "flex", flexDirection: "column", gap: "12px" },
  panel: {
    borderRadius: "var(--radius-md)",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-solid)",
    padding: "10px 12px",
    display: "flex",
    flexDirection: "column",
    gap: "8px",
  },
  panelTitle: { fontSize: "0.8rem", fontWeight: 700, color: "var(--color-text)" },
  commentRow: {
    display: "flex",
    flexDirection: "column",
    gap: "3px",
    padding: "7px 0",
    borderTop: "1px solid var(--color-border)",
  },
  commentHead: {
    display: "flex",
    alignItems: "center",
    gap: "6px",
    fontSize: "0.72rem",
    color: "var(--color-text-muted)",
  },
  commentBody: { fontSize: "0.78rem", color: "var(--color-text)", lineHeight: 1.5, whiteSpace: "pre-wrap" },
  epRow: { display: "flex", flexWrap: "wrap", gap: "6px" },
};

function TabButton({ active, onClick, children }) {
  return h(
    "button",
    { type: "button", style: active ? { ...S.tab, ...S.tabActive } : S.tab, onClick },
    children,
  );
}

/* ────────────────────────────── 卡片 ────────────────────────────── */

function VideoCard({ video, onOpen, onDownload, onAuthor }) {
  const cover = mediaUrl(video.cover_url || (video.video && video.video.cover) || "", "image");
  const author = video.author || {};
  const stats = video.statistics || {};
  const isImage = video.media_type === "image";
  return h(
    "div",
    { style: S.card, onClick: () => onOpen(video), title: video.desc || "" },
    h(
      "div",
      { style: S.cover },
      cover
        ? h("img", {
            src: cover,
            alt: "",
            loading: "lazy",
            style: S.coverImg,
            onError: (event) => {
              event.currentTarget.style.visibility = "hidden";
            },
          })
        : null,
      isImage ? h("span", { style: S.badge }, "图集") : null,
    ),
    h(
      "div",
      { style: S.cardBody },
      h("div", { style: S.cardTitle }, video.desc || "（无标题）"),
      h(
        "div",
        { style: S.cardMeta },
        author.avatar_thumb
          ? h("img", { src: mediaUrl(author.avatar_thumb, "image"), alt: "", style: S.avatar })
          : null,
        h(
          "span",
          {
            style: { minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
            onClick: (event) => {
              event.stopPropagation();
              if (author.sec_uid) onAuthor(author);
            },
          },
          author.nickname || "未知作者",
        ),
      ),
      h(
        "div",
        { style: { ...S.cardMeta, justifyContent: "space-between" } },
        h(
          "span",
          null,
          stats.digg_count ? `${formatCount(stats.digg_count)} 赞` : "",
          stats.comment_count ? ` · ${formatCount(stats.comment_count)} 评论` : "",
        ),
        h(
          "button",
          {
            type: "button",
            style: S.buttonSmall,
            onClick: (event) => {
              event.stopPropagation();
              onDownload(video);
            },
          },
          "下载",
        ),
      ),
    ),
  );
}

function LiveCard({ room, onOpen }) {
  const cover = mediaUrl(room.cover || "", "image");
  return h(
    "div",
    { style: S.card, onClick: () => onOpen(room), title: room.title || "" },
    h(
      "div",
      { style: S.cover },
      cover
        ? h("img", {
            src: cover,
            alt: "",
            loading: "lazy",
            style: S.coverImg,
            onError: (event) => {
              event.currentTarget.style.visibility = "hidden";
            },
          })
        : null,
      h("span", { style: S.liveBadge }, "直播中"),
      room.viewers ? h("span", { style: { ...S.badge, left: "auto", right: "8px" } }, `${formatCount(room.viewers)} 人`) : null,
    ),
    h(
      "div",
      { style: S.cardBody },
      h("div", { style: S.cardTitle }, room.title || room.author || "直播间"),
      h("div", { style: S.cardMeta }, h("span", null, room.author || "")),
    ),
  );
}

/* ────────────────────────────── B 站（第二个平台） ────────────────────────────── */

/**
 * 用系统浏览器打开外部地址。
 *
 * 现在只在两个地方用：扫码失败时把 `qr.url` 交给浏览器、内置播放页右上角的
 * 「在浏览器打开」。抖音那个播放器浮层只认抖音的作品结构（`aweme_id` + 媒体
 * 地址），B 站的 MP4/DASH 塞不进去，所以 B 站的播放是自带的 `BiliPlayer`。
 *
 * 三级回落与 index chunk 里的 `Zg()` 一致：Rust 外壳注入的 pywebview 兼容
 * API → `window.open`（`--headless` 下浏览器里就是这么用）。
 */
function openExternal(url) {
  const text = String(url || "").trim();
  if (!/^https?:\/\//i.test(text)) return;
  try {
    if (window.pywebview && window.pywebview.api && window.pywebview.api.open_external_url) {
      window.pywebview.api.open_external_url(text);
      return;
    }
  } catch {
    /* 外壳不可用时继续走下面的回落 */
  }
  window.open(text, "_blank", "noopener,noreferrer");
}

const BILI_BASE = "https://www.bilibili.com";

/** B 站投稿卡片：条目结构与抖音完全不同（`bvid`/`statistics.play`/`author.name`）。 */
function BiliCard({ video, onOpen }) {
  const cover = mediaUrl(video.cover_url || "", "image");
  const author = video.author || {};
  const stats = video.statistics || {};
  const minutes = Math.floor((Number(video.duration) || 0) / 60);
  const seconds = String((Number(video.duration) || 0) % 60).padStart(2, "0");
  return h(
    "div",
    { style: S.card, onClick: () => onOpen(video), title: video.desc || video.title || "" },
    h(
      "div",
      { style: { ...S.cover, aspectRatio: "16 / 9" } },
      cover
        ? h("img", {
            src: cover,
            alt: "",
            loading: "lazy",
            style: S.coverImg,
            onError: (event) => {
              event.currentTarget.style.visibility = "hidden";
            },
          })
        : null,
      video.duration ? h("span", { style: S.badge }, `${minutes}:${seconds}`) : null,
    ),
    h(
      "div",
      { style: S.cardBody },
      h("div", { style: S.cardTitle }, video.title || "（无标题）"),
      h(
        "div",
        { style: S.cardMeta },
        author.avatar
          ? h("img", { src: mediaUrl(author.avatar, "image"), alt: "", style: S.avatar })
          : null,
        h(
          "span",
          {
            style: { minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
            onClick: (event) => {
              event.stopPropagation();
              if (author.mid) openExternal(`${BILI_BASE}/space/${author.mid}`);
            },
          },
          author.name || "未知 UP 主",
        ),
      ),
      h(
        "div",
        { style: { ...S.cardMeta, justifyContent: "space-between" } },
        h("span", null, `${formatCount(stats.play)} 播放 · ${formatCount(stats.danmaku)} 弹幕`),
        h("span", { style: S.hint, padding: 0 }, relTime(video.pubdate)),
      ),
    ),
  );
}

function BiliGrid({ videos, onOpen, onMore, hasMore, busy }) {
  if (!videos.length) {
    return h("div", { style: S.hint }, busy ? "正在加载…" : "这里还没有内容");
  }
  return h(
    "div",
    null,
    h(
      "div",
      { style: S.grid },
      videos.map((video) => h(BiliCard, { key: video.bvid, video, onOpen })),
    ),
    hasMore
      ? h(
          "div",
          { style: S.footer },
          h(
            "button",
            {
              type: "button",
              style: S.buttonGhost,
              disabled: busy,
              onClick: () => {
                if (!busy) onMore();
              },
            },
            busy ? "正在加载…" : "加载更多",
          ),
        )
      : null,
  );
}

/* ─────────────────── B 站搜索子页（热搜词 / 建议词 / 视频 / 用户）─────────────────── */

/**
 * 搜索子页。
 *
 * 三个后端接口的分工（都是访客可用，实测过）：
 * - `POST /api/bili/hot_search`：进页面就拉，填满「大家正在搜」；
 * - `POST /api/bili/suggest`：输入 400ms 后拉建议词（**另一个域**，
 *   `s.search.bilibili.com`，api 域会回 HTML）；
 * - `POST /api/bili/search`：一次给 `videos` + `users` 两组，页签只是本地切换，
 *   不重复请求。`has_more` 由后端按 `page < numPages` 算。
 *
 * 标题里的 `<em class="keyword">` 已由后端剥掉（`strip_search_markup`），
 * 这里当纯文本渲染。
 */
function BiliSearch({ onOpen, onLog }) {
  const [keyword, setKeyword] = useState("");
  const [terms, setTerms] = useState([]);
  const [hot, setHot] = useState({ words: [], loaded: false });
  const [view, setView] = useState("video");
  const [error, setError] = useState("");
  const [res, setRes] = useState({
    keyword: "",
    videos: [],
    users: [],
    page: 0,
    pages: 0,
    total: 0,
    busy: false,
    done: false,
  });
  const seq = useRef(0);

  // 「大家正在搜」只拉一次；失败就静默留空（搜索框本身还能用）。
  useEffect(() => {
    let alive = true;
    (async () => {
      try {
        const data = await postJson("/api/bili/hot_search", { limit: 12 });
        if (alive) setHot({ words: Array.isArray(data.words) ? data.words : [], loaded: true });
      } catch {
        if (alive) setHot({ words: [], loaded: true });
      }
    })();
    return () => {
      alive = false;
    };
  }, []);

  // 建议词：防抖 400ms，并且过滤掉「跟输入完全相同」的那条。
  useEffect(() => {
    const text = keyword.trim();
    if (!text) {
      setTerms([]);
      return undefined;
    }
    const timer = window.setTimeout(async () => {
      try {
        const data = await postJson("/api/bili/suggest", { term: text });
        const list = Array.isArray(data.terms) ? data.terms : [];
        setTerms(list.filter((word) => word && word !== text).slice(0, 8));
      } catch {
        setTerms([]);
      }
    }, 400);
    return () => window.clearTimeout(timer);
  }, [keyword]);

  const runSearch = useCallback(
    async (raw, page, append) => {
      const text = String(raw == null ? keyword : raw).trim();
      if (!text) return;
      const mine = ++seq.current;
      setError("");
      setRes((prev) => ({ ...prev, busy: true }));
      if (!append) {
        setKeyword(text);
        setTerms([]);
      }
      try {
        const data = await postJson("/api/bili/search", { keyword: text, page: page || 1 });
        if (mine !== seq.current) return;
        const videos = Array.isArray(data.videos) ? data.videos : [];
        const users = Array.isArray(data.users) ? data.users : [];
        setRes((prev) => ({
          keyword: text,
          videos: append ? prev.videos.concat(videos) : videos,
          users: append ? prev.users.concat(users) : users,
          page: Number(data.page) || page || 1,
          pages: Number(data.pages) || 0,
          total: Number(data.total) || 0,
          busy: false,
          done: true,
        }));
        if (onLog) onLog(`B 站搜索「${text}」：${videos.length} 视频 / ${users.length} 用户`, "info");
      } catch (err) {
        if (mine !== seq.current) return;
        setRes((prev) => ({ ...prev, busy: false, done: true }));
        setError(err && err.message ? err.message : String(err));
      }
    },
    [keyword, onLog],
  );

  const showHot = !res.done && !res.busy;
  const hasMore = res.page > 0 && res.pages > 0 && res.page < res.pages;

  return h(
    "div",
    null,
    h(
      "form",
      {
        style: S.head,
        onSubmit: (event) => {
          event.preventDefault();
          runSearch(keyword, 1, false);
        },
      },
      h("input", {
        style: S.input,
        placeholder: "搜 B 站视频 / UP 主（访客也能搜）",
        value: keyword,
        onChange: (event) => setKeyword(event.target.value),
      }),
      h("button", { type: "submit", style: S.button }, res.busy ? "搜索中…" : "搜索"),
    ),
    terms.length
      ? h(
          "div",
          { style: S.suggestBox },
          terms.map((word) =>
            h("button", { key: word, type: "button", style: S.suggestChip, onClick: () => runSearch(word, 1, false) }, word),
          ),
        )
      : null,
    error ? h("div", { style: S.error }, error) : null,
    showHot
      ? h(
          "div",
          null,
          h("div", { style: { ...S.hint, padding: "4px 0 10px" } }, "大家正在搜"),
          hot.words.length
            ? h(
                "div",
                { style: S.hotList },
                hot.words.map((item, index) =>
                  h(
                    "div",
                    { key: `${item.keyword}-${index}`, style: S.hotRow, onClick: () => runSearch(item.keyword, 1, false) },
                    h("span", { style: S.hotIndex }, String(index + 1)),
                    h("span", { style: S.hotWord }, item.show_name || item.keyword),
                  ),
                ),
              )
            : h("div", { style: S.hint }, hot.loaded ? "热搜暂时取不到（风控或网络），直接输入关键词也行" : "正在加载热搜…"),
        )
      : null,
    res.done
      ? h(
          "div",
          null,
          h(
            "div",
            { style: S.head },
            h(
              "span",
              { style: S.chip },
              `「${res.keyword}」共 ${formatCount(res.total)} 条${res.pages ? ` · 第 ${res.page}/${res.pages} 页` : ""}`,
            ),
            h(TabButton, { active: view === "video", onClick: () => setView("video") }, `视频 ${res.videos.length}`),
            h(TabButton, { active: view === "user", onClick: () => setView("user") }, `UP 主 ${res.users.length}`),
          ),
          view === "video"
            ? h(BiliGrid, {
                videos: res.videos,
                busy: res.busy,
                hasMore,
                onOpen,
                onMore: () => runSearch(res.keyword, res.page + 1, true),
              })
            : h(
                "div",
                { style: S.hotList },
                res.users.length
                  ? res.users.map((user) =>
                      h(
                        "div",
                        {
                          key: String(user.mid),
                          style: { ...S.userRow, cursor: "pointer" },
                          title: user.sign || "",
                          onClick: () => openExternal(`${BILI_BASE}/space/${user.mid}`),
                        },
                        user.avatar
                          ? h("img", { src: mediaUrl(user.avatar, "image"), alt: "", style: S.userAvatar })
                          : null,
                        h(
                          "div",
                          { style: { minWidth: 0, display: "flex", flexDirection: "column", gap: "2px" } },
                          h("span", { style: { fontSize: "0.85rem", fontWeight: 700, color: "var(--color-text)" } }, user.name),
                          h(
                            "span",
                            { style: { fontSize: "0.72rem", color: "var(--color-text-muted)" } },
                            `${formatCount(user.fans)} 粉丝 · ${formatCount(user.videos)} 投稿`,
                          ),
                          user.sign
                            ? h(
                                "span",
                                {
                                  style: {
                                    fontSize: "0.72rem",
                                    color: "var(--color-text-muted)",
                                    overflow: "hidden",
                                    textOverflow: "ellipsis",
                                    whiteSpace: "nowrap",
                                  },
                                },
                                user.sign,
                              )
                            : null,
                        ),
                      ),
                    )
                  : h("div", { style: S.hint }, "这次没有匹配到 UP 主"),
              ),
        )
      : null,
  );
}

/* ───────────────────────── B 站排行子页 ───────────────────────── */

/** 分区 id 取自 B 站网页版的分区表；`rid=0` 是全站。 */
const BILI_RIDS = [
  { rid: 0, label: "全站" },
  { rid: 1, label: "动画" },
  { rid: 3, label: "音乐" },
  { rid: 4, label: "游戏" },
  { rid: 5, label: "娱乐" },
  { rid: 36, label: "知识" },
  { rid: 119, label: "鬼畜" },
  { rid: 129, label: "舞蹈" },
  { rid: 160, label: "生活" },
  { rid: 181, label: "影视" },
  { rid: 188, label: "数码" },
];

/**
 * 排行榜子页。后端 `/api/bili/ranking` 走未签名的 `/x/web-interface/ranking/v2`，
 * 访客 `code:0`，一次 100 条，所以没有翻页（`hasMore` 恒 false）。
 */
function BiliRank({ onOpen, onLog }) {
  const [rid, setRid] = useState(0);
  const [state, setState] = useState({ videos: [], note: "", busy: false, loaded: false });
  const [error, setError] = useState("");
  const seq = useRef(0);

  useEffect(() => {
    const mine = ++seq.current;
    setState((prev) => ({ ...prev, busy: true }));
    setError("");
    (async () => {
      try {
        const data = await postJson("/api/bili/ranking", { rid, type: "all" });
        if (mine !== seq.current) return;
        const videos = Array.isArray(data.videos) ? data.videos : [];
        setState({ videos, note: String(data.note || ""), busy: false, loaded: true });
        if (onLog) onLog(`B 站排行 rid=${rid}：${videos.length} 条`, "info");
      } catch (err) {
        if (mine !== seq.current) return;
        setState((prev) => ({ ...prev, busy: false, loaded: true }));
        setError(err && err.message ? err.message : String(err));
      }
    })();
  }, [rid, onLog]);

  return h(
    "div",
    null,
    h(
      "div",
      { style: S.tabs },
      BILI_RIDS.map((item) =>
        h(TabButton, { key: String(item.rid), active: item.rid === rid, onClick: () => setRid(item.rid) }, item.label),
      ),
    ),
    state.note ? h("div", { style: { ...S.hint, padding: "0 0 10px" } }, state.note) : null,
    error ? h("div", { style: S.error }, error) : null,
    state.busy && !state.videos.length ? h("div", { style: S.hint }, "正在加载排行榜…") : null,
    state.loaded ? h(BiliGrid, { videos: state.videos, busy: state.busy, hasMore: false, onOpen }) : null,
  );
}

/* ───────────────────── B 站番剧 / 影视子页（PGC）───────────────────── */

/**
 * PGC（番剧/影视）跟 UGC 视频是**两套 API**，这个子页只走 PGC 那三个：
 *
 *   `/api/bili/pgc_timeline`  `/pgc/web/timeline`  番剧更新表（按天）
 *   `/api/bili/pgc_season`    `/pgc/view/web/season` 季度详情 + 全部分集
 *   `/api/bili/pgc_playurl`   `/pgc/player/web/playurl` 单集取流（渐进式 MP4）
 *
 * 三个都是**未签名、访客可用**的读接口；番剧分辨率上限跟账号走（非大会员通常
 * 720P 封顶），所以后端拿不到目标 `qn` 时不报错，这里就按实际下发的播。
 *
 * ★ 前端不用关心 `result` 与 `data` 的区别 —— 后端已经把 PGC 的 `result`
 * 归一成跟 UGC 一致的形状（`duration` 也从毫秒换成秒）。
 *
 * ★ 两个分栏是**两种不同的东西**，别混：
 *   - 更新表（`pgc_timeline`）：只有**真有排期**的三类。实测 2026-12-14 逐 types 数条目，
 *     1 番剧 28 集 / 4 国创 16 集 / 3 纪录片 2 集有内容；2 电影 / 5 电视剧 / 7 综艺
 *     都回 `code:0` 但每集为空 —— 它们本来就没有「每周更新」概念，所以不给它们留入口。
 *   - 排行榜（`pgc_rank`）：五类都有榜（实测 season_type 1→98 条、2→48、3→50、4→46、5→50），
 *     `day=3` 三日榜，`day=7` 周榜。电影/电视剧想看内容就看这里。
 */
const BILI_PGC_TYPES = [
  { types: 1, label: "番剧" },
  { types: 4, label: "国创" },
  { types: 3, label: "纪录片" },
];

/** 番剧榜的 `season_type`（实测 1=番剧 98 条、2=电影 48、3=纪录片 50、4=国创 46、5=电视剧 50）。 */
const BILI_PGC_RANK_TYPES = [
  { season_type: 1, label: "番剧" },
  { season_type: 2, label: "电影" },
  { season_type: 4, label: "国创" },
  { season_type: 3, label: "纪录片" },
  { season_type: 5, label: "电视剧" },
];

const BILI_WEEK = ["", "周一", "周二", "周三", "周四", "周五", "周六", "周日"];

/**
 * 季度页一屏先渲染多少集。
 *
 * ★ 2026-12-15 实测：`名侦探柯南（中配）` 1283 集、`蜡笔小新` 873 集、`银魂` 200 集，
 * 榜单点进去一次性铺 1283 张卡 → **9224 个 DOM 节点 + 1284 个 `<img>`**，
 * 页面能出不报错，但 CDP 截图直接超时（renderer 忙到不响应协议调用），
 * 用户侧表现为进详情页卡两三秒、滚动手感发涩。所以长番只先铺一页，
 * 底部给「再加载 N 集」，短番一页就够、行为跟以前完全一样。
 */
const BILI_EP_PAGE = 120;

/**
 * 番剧榜卡片：比更新表的卡片多「名次」和「评分」「追番」三样。
 * `rank` 是接口给的 `order`/`rank`，缺省就用数组下标 +1（榜单一律按名次排）。
 */
function BiliPgcRankCard({ show, index, onOpen }) {
  const cover = mediaUrl(show.cover_url || "", "image");
  const rank = Number(show.rank) || index + 1;
  const stat = show.stat || {};
  return h(
    "div",
    { style: S.card, onClick: () => onOpen(show), title: show.title || "" },
    h(
      "div",
      { style: S.cover },
      cover
        ? h("img", {
            src: cover,
            alt: "",
            loading: "lazy",
            style: S.coverImg,
            onError: (event) => {
              event.currentTarget.style.visibility = "hidden";
            },
          })
        : null,
      h("span", { style: S.badge }, `No.${rank}`),
      show.rating ? h("span", { style: { ...S.badge, left: "auto", right: "8px" } }, show.rating) : null,
    ),
    h(
      "div",
      { style: S.cardBody },
      h("div", { style: S.cardTitle }, show.title || "（无标题）"),
      h("div", { style: S.cardMeta }, show.new_ep || show.badge || ""),
      h(
        "div",
        { style: S.cardMeta },
        h("span", null, `${formatCount(stat.play)} 播放`),
        stat.follow ? h("span", { style: { marginLeft: "auto" } }, `${formatCount(stat.follow)} 追番`) : null,
      ),
    ),
  );
}

/**
 * 番剧排行榜（`/api/bili/pgc_rank`）。更新表里没有的电影/电视剧，内容入口在这儿。
 * 榜单恒按名次排，所以**不做分页**（接口也不给 page），换分类/换周期就是换一屏。
 */
function BiliPgcRank({ onOpenSeason, onLog }) {
  const [seasonType, setSeasonType] = useState(1);
  const [day, setDay] = useState(3);
  const [state, setState] = useState({ shows: [], hint: "", busy: false, loaded: false });
  const [error, setError] = useState("");
  const seq = useRef(0);

  useEffect(() => {
    const mine = ++seq.current;
    setState((prev) => ({ ...prev, busy: true }));
    setError("");
    postJson("/api/bili/pgc_rank", { season_type: seasonType, day })
      .then((data) => {
        if (mine !== seq.current) return;
        const shows = Array.isArray(data.shows) ? data.shows : [];
        setState({ shows, hint: String(data.empty_hint || ""), busy: false, loaded: true });
        if (onLog) onLog(`B 站番剧榜 season_type=${seasonType} day=${day}：${shows.length} 条`, "info");
      })
      .catch((err) => {
        if (mine !== seq.current) return;
        setState((prev) => ({ ...prev, busy: false, loaded: true }));
        setError(err && err.message ? err.message : String(err));
      });
  }, [seasonType, day, onLog]);

  return h(
    "div",
    null,
    h(
      "div",
      { style: S.tabs },
      BILI_PGC_RANK_TYPES.map((item) =>
        h(
          TabButton,
          { key: String(item.season_type), active: item.season_type === seasonType, onClick: () => setSeasonType(item.season_type) },
          item.label,
        ),
      ),
    ),
    h(
      "div",
      { style: S.tabs },
      [{ day: 3, label: "三日榜" }, { day: 7, label: "一周榜" }].map((item) =>
        h(TabButton, { key: String(item.day), active: item.day === day, onClick: () => setDay(item.day) }, item.label),
      ),
    ),
    error ? h("div", { style: S.error }, error) : null,
    state.busy && !state.shows.length ? h("div", { style: S.hint }, "正在加载番剧榜…") : null,
    state.loaded && !state.shows.length && !error
      ? h("div", { style: S.hint }, state.hint || "这个分类暂时没有榜单")
      : null,
    state.shows.length
      ? h(
          "div",
          { style: S.grid },
          state.shows.map((show, index) =>
            h(BiliPgcRankCard, {
              key: String(show.season_id),
              show,
              index,
              onOpen: (picked) => onOpenSeason(Number(picked.season_id) || 0),
            }),
          ),
        )
      : null,
  );
}

function BiliPgcCard({ ep, onOpen }) {
  const cover = mediaUrl(ep.cover || "", "image");
  return h(
    "div",
    { style: S.card, onClick: () => onOpen(ep), title: ep.title || "" },
    h(
      "div",
      { style: S.cover },
      cover
        ? h("img", {
            src: cover,
            alt: "",
            loading: "lazy",
            style: S.coverImg,
            onError: (event) => {
              event.currentTarget.style.visibility = "hidden";
            },
          })
        : null,
      ep.pub_time ? h("span", { style: S.badge }, ep.pub_time) : null,
    ),
    h(
      "div",
      { style: S.cardBody },
      h("div", { style: S.cardTitle }, ep.title || "（无标题）"),
      // 更新表的 `pub_index`（"第2话"）和季度的 `index`（"2"）是两种字段，卡片两种都要认。
      h(
        "div",
        { style: S.cardMeta },
        ep.pub_index || ep.index || "",
        ep.episode_id ? h("span", null, `ep${ep.episode_id}`) : null,
      ),
    ),
  );
}

/**
 * 单集播放页。跟 `BiliPlayer` 同一个套路（渐进式 MP4 + 备份线路切状态），
 * 差别只是取流接口和分集来源：这里分集是季度里的 `episodes`，不是 bvid。
 *
 * ★ 弹幕 / 预览帧 / 评语这三样 PGC 没有自己的接口，但**现有的 UGC 接口直接认番剧的
 * `cid` / `bvid` / `aid`**（实测 ep8557749：`seg.so` 三段共 6 KB、`videoshot` 170 帧、
 * 未签名的 `reply/main` 访客 `code:0` 有 3 条），所以这里复用 `/api/bili/danmaku`、
 * `/api/bili/preview`、`/api/bili/comments`，一个新后端接口都不用加。
 */
function BiliPgcPlayer({ ep, episodes, onPick, onBack, onLog, loggedIn }) {
  const [play, setPlay] = useState(null);
  const [line, setLine] = useState(0);
  const [qn, setQn] = useState(0);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [danmaku, setDanmaku] = useState([]);
  const [danmakuOn, setDanmakuOn] = useState(true);
  const [preview, setPreview] = useState(null);
  const [comments, setComments] = useState({ items: [], offset: "", hasMore: false, total: 0 });
  const videoRef = useRef(null);
  const boxRef = useRef(null);
  useDanmaku(videoRef, boxRef, danmaku, danmakuOn);

  const epBvid = String(ep.bvid || "");
  const epAid = Number(ep.aid) || 0;
  const epCid = Number(ep.cid) || 0;
  const epSeconds = Number(ep.duration) || 0;

  useEffect(() => {
    let alive = true;
    setPlay(null);
    setLine(0);
    setError("");
    setNotice("");
    const body = { ep_id: Number(ep.ep_id) || 0, cid: Number(ep.cid) || 0, mode: "mp4" };
    if (qn > 0) body.qn = qn;
    postJson("/api/bili/pgc_playurl", body)
      .then((data) => {
        if (!alive) return;
        setPlay(data.play || null);
        if (onLog) onLog(`B 站番剧 ep${ep.ep_id}：${(data.play && data.play.quality_label) || "已取流"}`, "info");
      })
      .catch((err) => {
        if (alive) setError(err && err.message ? err.message : String(err));
      });
    return () => {
      alive = false;
    };
  }, [ep, qn, onLog]);

  // 弹幕按 cid 取，跟 UGC 一模一样；失败静默（没弹幕也能看）。
  useEffect(() => {
    if (!epCid) return undefined;
    let alive = true;
    setDanmaku([]);
    postJson("/api/bili/danmaku", { cid: epCid, duration: epSeconds })
      .then((data) => {
        if (!alive) return;
        const list = Array.isArray(data.items) ? data.items : [];
        setDanmaku(list);
        if (onLog) onLog(`B 站番剧弹幕：${list.length} 条`, "info");
      })
      .catch(() => {
        if (alive) setDanmaku([]);
      });
    return () => {
      alive = false;
    };
  }, [epCid, epSeconds, onLog]);

  // 预览帧要 bvid + cid；番剧分集通常带 bvid，没有就不显示进度条缩略图。
  useEffect(() => {
    if (!epCid || !epBvid) return undefined;
    let alive = true;
    setPreview(null);
    postJson("/api/bili/preview", { bvid: epBvid, cid: epCid })
      .then((data) => {
        if (alive) setPreview(data.preview || null);
      })
      .catch(() => {
        if (alive) setPreview(null);
      });
    return () => {
      alive = false;
    };
  }, [epCid, epBvid]);

  // 评语：番剧分集有 aid，走未签名的 reply/main（跟 UGC 同一条路）。
  const loadComments = useCallback(
    async (offset, append) => {
      if (!epAid) return;
      try {
        const data = await postJson("/api/bili/comments", { aid: epAid, offset: offset || "" });
        const list = Array.isArray(data.items) ? data.items : [];
        setComments((prev) => ({
          items: append ? prev.items.concat(list) : list,
          offset: String(data.next_offset || ""),
          hasMore: Boolean(data.has_more),
          total: Number(data.total) || 0,
        }));
      } catch {
        /* 番剧关评或风控时静默，不打断播放 */
      }
    },
    [epAid],
  );

  useEffect(() => {
    setComments({ items: [], offset: "", hasMore: false, total: 0 });
    if (!epAid) return;
    loadComments("", false);
    // 只在 aid 变化时重拉第一页。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [epAid]);

  const mp4 = play && play.mp4 ? play.mp4 : null;
  // 跟 UGC 播放页同一套「线路 = 状态」的处理：直接写 el.src 会被重渲刷回去。
  const lines = useMemo(() => {
    const primary = (mp4 && mp4.url) || "";
    const backups = (mp4 && Array.isArray(mp4.backup_urls) && mp4.backup_urls) || [];
    return [primary, ...backups].filter((url) => url);
  }, [mp4]);
  const src = line < lines.length ? `/api/bili/stream?url=${encodeURIComponent(lines[line] || "")}` : "";
  const canPlay = Boolean(src);

  const handleMediaError = useCallback(() => {
    if (line + 1 < lines.length) {
      setLine(line + 1);
      setNotice(`主线路不可用，已切到备份线路 ${line + 1}`);
      return;
    }
    setError("播放失败：所有线路都取不到数据（这一集可能要大会员或不在当前地区）");
  }, [line, lines.length]);

  const label = (item) => `${item.index ? `${item.index} ` : ""}${item.title || ""}`.trim() || `ep${item.ep_id}`;
  const accept = play && Array.isArray(play.accept) ? play.accept : [];

  return h(
    "div",
    null,
    h(
      "div",
      { style: S.head },
      h("button", { type: "button", style: S.buttonGhost, onClick: onBack }, "← 返回季度"),
      h("div", { style: { ...S.title, marginRight: 0 } }, label(ep)),
      // 番剧清晰度上限跟账号走（非大会员常见 720P 封顶），所以选项完全按接口下发的画。
      accept.length > 1
        ? h(
            "select",
            {
              value: String(qn || (play && play.quality) || ""),
              style: { ...S.input, flex: "0 0 150px", minWidth: "130px", height: "32px" },
              onChange: (event) => setQn(Number(event.target.value) || 0),
            },
            accept.map((option) =>
              h(
                "option",
                { key: option.qn, value: String(option.qn) },
                `${option.label}${option.need_login ? "（登录解锁）" : ""}${option.need_vip ? "（大会员）" : ""}`,
              ),
            ),
          )
        : null,
      h(
        "button",
        {
          type: "button",
          style: S.buttonGhost,
          onClick: () => openExternal(`${BILI_BASE}/bangumi/play/ep${ep.ep_id}`),
        },
        "在浏览器打开",
      ),
      h(
        "button",
        {
          type: "button",
          style: S.buttonGhost,
          onClick: () => setDanmakuOn((prev) => !prev),
        },
        danmakuOn ? `弹幕 开（${danmaku.length}）` : "弹幕 关",
      ),
    ),
    notice ? h("div", { style: { ...S.hint, padding: "0 0 10px" } }, notice) : null,
    error ? h("div", { style: S.error }, error) : null,
    h(
      "div",
      { style: S.stage },
      h(
        "div",
        { style: S.playerCol },
        h(
          "div",
          { style: S.playerBox, ref: boxRef },
          canPlay
            ? h("video", {
                key: src,
                ref: videoRef,
                style: S.video,
                src,
                controls: true,
                autoPlay: true,
                playsInline: true,
                onError: handleMediaError,
              })
            : null,
          h("div", { style: S.dmLayer }),
        ),
        !canPlay ? h("div", { style: S.hint }, play ? "这一集没有可内置播放的 MP4 流（可能只有 DASH 或要大会员），可以点右上角在浏览器打开。" : "正在取播放地址…") : null,
        canPlay ? h(BiliPreviewStrip, { preview, duration: epSeconds, videoRef, chapters: [] }) : null,
        play && play.quality_label ? h("div", { style: S.cardMeta }, `当前 ${play.quality_label}`) : null,
        episodes.length > 1
          ? h(
              "div",
              { style: S.panel },
              h("div", { style: S.panelTitle }, `分集（${episodes.length}）`),
              h(
                "div",
                { style: S.epRow },
                episodes.map((item) =>
                  h(
                    "button",
                    {
                      key: String(item.ep_id),
                      type: "button",
                      style: item.ep_id === ep.ep_id ? { ...S.buttonSmall, borderColor: "var(--color-accent)" } : S.buttonSmall,
                      title: item.title || "",
                      onClick: () => {
                        if (item.ep_id !== ep.ep_id) onPick(item);
                      },
                    },
                    label(item),
                  ),
                ),
              ),
            )
          : null,
        loggedIn
          ? null
          : h("div", { style: { ...S.hint, padding: "4px 0" } }, "未登录也能看：番剧按访客上限下发清晰度（通常 720P）。"),
        h(
          "div",
          { style: S.panel },
          h("div", { style: S.panelTitle }, `评语 ${comments.total ? `（${formatCount(comments.total)}）` : ""}`),
          comments.items.length
            ? comments.items.map((item) =>
                h(BiliCommentRow, { key: String(item.rpid), item, aid: epAid, pinned: item.pinned }),
              )
            : h("div", { style: S.hint, padding: "4px 0" }, epAid ? "这一集还没有评语（或未开放评语）" : "分集没给 aid，取不到评语"),
          comments.hasMore
            ? h(
                "button",
                {
                  type: "button",
                  style: S.buttonGhost,
                  onClick: () => loadComments(comments.offset, true),
                },
                "加载更多评语",
              )
            : null,
        ),
      ),
    ),
  );
}

/** 季度详情页：封面/简介/分集列表，点一集进播放页。 */
function BiliSeason({ seasonId, onBack, onLog, loggedIn }) {
  const [season, setSeason] = useState(null);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState("");
  const [ep, setEp] = useState(null);
  // 长番分页铺卡（见 `BILI_EP_PAGE`）；换季度时由下面的 effect 重置。
  const [epLimit, setEpLimit] = useState(BILI_EP_PAGE);

  useEffect(() => {
    let alive = true;
    setBusy(true);
    setError("");
    setEpLimit(BILI_EP_PAGE);
    postJson("/api/bili/pgc_season", { season_id: seasonId })
      .then((data) => {
        if (!alive) return;
        const info = data.season || null;
        setSeason(info);
        setBusy(false);
        if (onLog) onLog(`B 站季度 ${seasonId}：${((info && info.episodes) || []).length} 集`, "info");
      })
      .catch((err) => {
        if (!alive) return;
        setBusy(false);
        setError(err && err.message ? err.message : String(err));
      });
    return () => {
      alive = false;
    };
  }, [seasonId, onLog]);

  if (ep) {
    return h(BiliPgcPlayer, {
      key: `ep-${ep.ep_id}`,
      ep,
      episodes: (season && season.episodes) || [],
      onPick: (next) => setEp(next),
      onBack: () => setEp(null),
      onLog,
      loggedIn,
    });
  }

  const episodes = season && Array.isArray(season.episodes) ? season.episodes : [];
  const styles = (season && season.styles) || [];
  const areas = (season && season.areas) || [];
  const stat = (season && season.stat) || {};
  const cover = season && season.cover ? mediaUrl(season.cover, "image") : "";

  return h(
    "div",
    null,
    h(
      "div",
      { style: S.head },
      h("button", { type: "button", style: S.buttonGhost, onClick: onBack }, "← 返回列表"),
      h("div", { style: { ...S.title, marginRight: 0 } }, (season && season.title) || `季度 ${seasonId}`),
      season ? h("span", { style: S.chip }, `${season.total || episodes.length} 集`) : null,
      h(
        "button",
        {
          type: "button",
          style: S.buttonGhost,
          onClick: () => openExternal(`${BILI_BASE}/bangumi/play/ss${seasonId}`),
        },
        "在浏览器打开",
      ),
    ),
    error ? h("div", { style: S.error }, error) : null,
    busy && !season ? h("div", { style: S.hint }, "正在加载季度信息…") : null,
    season
      ? h(
          "div",
          { style: S.stage },
          cover ? h("img", { src: cover, alt: "", style: { flex: "0 0 180px", width: "180px", borderRadius: "var(--radius-md)", objectFit: "cover" } }) : null,
          h(
            "div",
            { style: { flex: "1 1 320px", minWidth: "260px", display: "flex", flexDirection: "column", gap: "8px" } },
            styles.length || areas.length
              ? h(
                  "div",
                  { style: { ...S.epRow, gap: "6px" } },
                  styles.map((name) => h("span", { key: `st-${name}`, style: S.suggestChip }, name)),
                  areas.map((name) => h("span", { key: `ar-${name}`, style: S.suggestChip }, name)),
                )
              : null,
            h(
              "div",
              { style: S.cardMeta },
              h("span", null, `${formatCount(stat.views)} 播放`),
              h("span", null, `· ${formatCount(stat.favorites)} 追番`),
              h("span", null, `· ${formatCount(stat.likes)} 点赞`),
              season.newest_ep ? h("span", null, `· 更新到 ${season.newest_ep}`) : null,
            ),
            season.evaluate ? h("div", { style: { ...S.hint, padding: 0, color: "var(--color-text-secondary)" } }, season.evaluate) : null,
          ),
        )
      : null,
    episodes.length
      ? h(
          "div",
          { style: { marginTop: "14px" } },
          h("div", { style: { ...S.panelTitle, marginBottom: "8px" } }, `分集（${episodes.length}）`),
          h(
            "div",
            { style: S.grid },
            episodes.slice(0, epLimit).map((item) =>
              h(BiliPgcCard, {
                key: String(item.ep_id),
                ep: item,
                onOpen: (picked) => setEp(picked),
              }),
            ),
          ),
          episodes.length > epLimit
            ? h(
                "div",
                { style: { marginTop: "12px" } },
                h(
                  "button",
                  {
                    type: "button",
                    style: S.buttonGhost,
                    onClick: () => setEpLimit((prev) => prev + BILI_EP_PAGE),
                  },
                  `再加载 ${Math.min(BILI_EP_PAGE, episodes.length - epLimit)} 集（已显示 ${epLimit}/${episodes.length}）`,
                ),
              )
            : null,
        )
      : busy
        ? null
        : h("div", { style: S.hint }, "这个季度没有可播的分集"),
  );
}

/**
 * 番剧子页：两个模式，上面一排切。
 *   「更新表」按天分组（`pgc_timeline`，只有番剧/国创/纪录片有）；
 *   「排行榜」五类都有（`pgc_rank`），电影/电视剧只有这里能进。
 * 点卡片进季度详情，季度里再点分集进 `BiliPgcPlayer`。
 */
function BiliBangumi({ onLog, loggedIn }) {
  const [mode, setMode] = useState("timeline");
  const [types, setTypes] = useState(1);
  const [state, setState] = useState({ days: [], busy: false, loaded: false });
  const [error, setError] = useState("");
  const [seasonId, setSeasonId] = useState(0);
  const seq = useRef(0);

  useEffect(() => {
    if (mode !== "timeline") return undefined;
    const mine = ++seq.current;
    setState((prev) => ({ ...prev, busy: true }));
    setError("");
    postJson("/api/bili/pgc_timeline", { types })
      .then((data) => {
        if (mine !== seq.current) return;
        const days = Array.isArray(data.days) ? data.days : [];
        setState({ days, busy: false, loaded: true });
        if (onLog) onLog(`B 站更新表 types=${types}：${days.length} 天`, "info");
      })
      .catch((err) => {
        if (mine !== seq.current) return;
        setState((prev) => ({ ...prev, busy: false, loaded: true }));
        setError(err && err.message ? err.message : String(err));
      });
    return undefined;
  }, [mode, types, onLog]);

  if (seasonId) {
    return h(BiliSeason, { key: `ss-${seasonId}`, seasonId, onBack: () => setSeasonId(0), onLog, loggedIn });
  }

  return h(
    "div",
    null,
    h(
      "div",
      { style: S.tabs },
      [{ key: "timeline", label: "更新表" }, { key: "rank", label: "排行榜" }].map((item) =>
        h(TabButton, { key: item.key, active: item.key === mode, onClick: () => setMode(item.key) }, item.label),
      ),
    ),
    mode === "rank"
      ? h(BiliPgcRank, { onLog, onOpenSeason: (id) => setSeasonId(id) })
      : h(
          "div",
          null,
          h(
            "div",
            { style: S.tabs },
            BILI_PGC_TYPES.map((item) =>
              h(TabButton, { key: String(item.types), active: item.types === types, onClick: () => setTypes(item.types) }, item.label),
            ),
          ),
          error ? h("div", { style: S.error }, error) : null,
          state.busy && !state.days.length ? h("div", { style: S.hint }, "正在加载更新表…") : null,
          state.loaded && !state.days.length && !error ? h("div", { style: S.hint }, "这一分类最近没有更新") : null,
          state.days.map((day) =>
            h(
              "div",
              { key: day.date || String(day.day_of_week), style: { marginBottom: "18px" } },
              h(
                "div",
                { style: { ...S.panelTitle, marginBottom: "8px" } },
                `${day.date || ""}${BILI_WEEK[Number(day.day_of_week)] ? ` · ${BILI_WEEK[Number(day.day_of_week)]}` : ""}`,
              ),
              h(
                "div",
                { style: S.grid },
                (day.episodes || []).map((item) =>
                  h(BiliPgcCard, {
                    key: `${day.date}-${item.season_id}-${item.episode_id}`,
                    ep: item,
                    onOpen: (picked) => setSeasonId(Number(picked.season_id) || 0),
                  }),
                ),
              ),
            ),
          ),
        ),
  );
}

/* ───────────────────── B 站互动栏（点赞/投币/收藏/关注）───────────────────── */

/**
 * 互动按钮栏。四个动作都是**写接口**，所以：
 * 1. 未登录时整栏只显示一句提示，按钮禁用 —— 不让用户点了才发现要登录；
 * 2. 每个动作都要用户**明确点击**，没有任何自动触发；
 * 3. 收藏要先拉 `/api/bili/fav_folders` 选一个收藏夹（B 站接口要 media_id）；
 * 4. 失败一律走 `onLog`，不吞掉。
 *
 * 状态初值来自 `/api/bili/interact_state`（只读）。接口对未登录回 null，
 * 这时按钮画成未选中 —— 不是错误。
 */
function BiliInteractBar({ loggedIn, aid, bvid, mid, onLog }) {
  const [state, setState] = useState({ liked: null, coins: null, favoured: null, following: null });
  const [folders, setFolders] = useState(null); // null = 没拉过；[] = 一个收藏夹都没有
  const [pickFolder, setPickFolder] = useState(false);
  const [busy, setBusy] = useState("");
  const [note, setNote] = useState("");
  const alive = useRef(true);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  useEffect(() => {
    if (!loggedIn || (!aid && !mid)) {
      setState({ liked: null, coins: null, favoured: null, following: null });
      return;
    }
    setState({ liked: null, coins: null, favoured: null, following: null });
    postJson("/api/bili/interact_state", { aid, mid })
      .then((data) => {
        if (!alive.current) return;
        setState({
          liked: typeof data.liked === "boolean" ? data.liked : null,
          coins: Number.isFinite(Number(data.coins)) ? Number(data.coins) : null,
          favoured: typeof data.favoured === "boolean" ? data.favoured : null,
          following: typeof data.following === "boolean" ? data.following : null,
        });
      })
      .catch(() => {
        /* 状态读不到就当未知，按钮显示为未选中 */
      });
  }, [loggedIn, aid, mid]);

  const run = useCallback(
    async (name, path, body, after) => {
      setBusy(name);
      setNote("");
      try {
        const data = await postJson(path, body);
        if (!alive.current) return;
        if (data.success === false) throw new Error(String(data.message || "操作失败"));
        after(data);
        if (onLog) onLog(`B 站 ${name}：成功`, "info");
      } catch (err) {
        const message = err && err.message ? err.message : String(err);
        if (alive.current) setNote(message);
        if (onLog) onLog(`B 站 ${name}：${message.slice(0, 80)}`, "error");
      } finally {
        if (alive.current) setBusy("");
      }
    },
    [onLog],
  );

  if (!loggedIn) {
    return h("div", { style: { ...S.hint, padding: "6px 0" } }, "登录 B 站后可点赞 / 投币 / 收藏 / 关注");
  }

  const toggleLike = () => {
    if (!aid && !bvid) return;
    const want = !state.liked;
    run("点赞", "/api/bili/like", { aid, bvid, like: want }, () => setState((prev) => ({ ...prev, liked: want })));
  };

  const giveCoin = () => {
    if (!aid && !bvid) return;
    // B 站投币不可撤销，所以默认只投 1 枚，并顺手点赞（用户点一次就完成常见组合）。
    run("投币", "/api/bili/coin", { aid, bvid, count: 1, also_like: true }, (data) => {
      setState((prev) => ({ ...prev, coins: (Number(prev.coins) || 0) + (Number(data.count) || 1), liked: true }));
    });
  };

  const toggleFollow = () => {
    if (!mid) return;
    const want = !state.following;
    run("关注", "/api/bili/follow", { mid, follow: want }, () => setState((prev) => ({ ...prev, following: want })));
  };

  // 收藏：已收藏时直接取消（B 站要 del_media_ids，但我们不知道当初存在哪个夹里，
  // 所以只处理「加入」；取消请去 B 站网页）。
  const openFav = async () => {
    if (!aid) {
      setNote("收藏需要 aid（详情里没拿到）");
      return;
    }
    if (state.favoured) {
      setNote("已收藏。取消收藏请到 B 站网页操作（需要知道原收藏夹 id）");
      return;
    }
    if (folders && folders.length) {
      setPickFolder((prev) => !prev);
      return;
    }
    setBusy("收藏");
    try {
      const data = await postJson("/api/bili/fav_folders", {});
      if (!alive.current) return;
      if (data.success === false) throw new Error(String(data.message || "取收藏夹失败"));
      const list = Array.isArray(data.folders) ? data.folders : [];
      setFolders(list);
      if (!list.length) {
        setNote("你没有自建收藏夹，先去 B 站网页建一个");
      } else {
        setPickFolder(true);
      }
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      if (alive.current) setNote(message);
    } finally {
      if (alive.current) setBusy("");
    }
  };

  const addTo = (folderId) => {
    setPickFolder(false);
    run("收藏", "/api/bili/fav", { aid, add_media_ids: String(folderId) }, () => setState((prev) => ({ ...prev, favoured: true })));
  };

  const chip = (active, label, onClick, disabled) =>
    h(
      "button",
      {
        type: "button",
        style: {
          ...S.buttonSmall,
          ...(active ? { borderColor: "var(--color-accent)", color: "var(--color-accent)" } : null),
        },
        disabled: Boolean(disabled),
        onClick,
      },
      label,
    );

  return h(
    "div",
    { style: { display: "flex", flexDirection: "column", gap: "6px" } },
    h(
      "div",
      { style: { display: "flex", gap: "6px", flexWrap: "wrap" } },
      chip(Boolean(state.liked), busy === "点赞" ? "点赞中…" : state.liked ? "已赞" : "点赞", toggleLike, Boolean(busy)),
      chip(
        Number(state.coins) > 0,
        busy === "投币" ? "投币中…" : Number(state.coins) > 0 ? `已投 ${state.coins} 币` : "投币",
        giveCoin,
        Boolean(busy) || Number(state.coins) >= 2,
      ),
      chip(
        Boolean(state.favoured),
        busy === "收藏" ? "处理中…" : state.favoured ? "已收藏" : "收藏",
        openFav,
        Boolean(busy),
      ),
      mid
        ? chip(
            Boolean(state.following),
            busy === "关注" ? "处理中…" : state.following ? "已关注" : "关注 UP",
            toggleFollow,
            Boolean(busy),
          )
        : null,
    ),
    pickFolder && folders
      ? h(
          "div",
          { style: S.epRow },
          folders.map((folder) =>
            h(
              "button",
              { key: String(folder.id), type: "button", style: S.suggestChip, onClick: () => addTo(folder.id) },
              `${folder.title}（${folder.media_count}）`,
            ),
          ),
        )
      : null,
    note ? h("div", { style: { fontSize: "0.72rem", color: "var(--color-text-muted)" } }, note) : null,
  );
}

/* ───────────────────────── 发弹幕（写接口，只在点击时发）───────────────────────── */

/**
 * 发一条弹幕。
 *
 * ★ 这是**写接口**：发出去就真到 B 站上了，撤不回来。所以：
 * 1. 未登录整块不渲染（后端也会拒绝，但别让用户白填）；
 * 2. 只在点「发送」时打 `/api/bili/dm_send`，输入框回车也算一次显式动作；
 * 3. `progress` 用**当前播放位置的毫秒数**，跟网页端一致；
 * 4. 成功后清空输入框并提示，失败保留输入内容（用户不用重打）。
 */
function BiliDmSender({ loggedIn, bvid, cid, videoRef, onLog }) {
  const [text, setText] = useState("");
  const [mode, setMode] = useState(1);
  const [color, setColor] = useState("#ffffff");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");

  if (!loggedIn) return null;

  const send = async () => {
    if (busy) return;
    const body = text.trim();
    if (!body) {
      setNote("先写点什么");
      return;
    }
    const el = videoRef.current;
    const progress = el ? Math.max(0, Math.round(Number(el.currentTime || 0) * 1000)) : 0;
    const hex = String(color || "#ffffff").replace("#", "");
    const value = parseInt(hex.length === 6 ? hex : "ffffff", 16);
    setBusy(true);
    setNote("");
    try {
      const data = await postJson("/api/bili/dm_send", {
        bvid,
        cid,
        text: body,
        progress_ms: progress,
        mode,
        color: Number.isFinite(value) ? value : 0xffffff,
        fontsize: 25,
      });
      if (data.success === false) throw new Error(String(data.message || "发送失败"));
      setText("");
      setNote(`已发到 ${clockText(progress / 1000)} 处`);
      if (onLog) onLog(`B 站弹幕：已发送「${body.slice(0, 20)}」`, "info");
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      setNote(message.slice(0, 120));
      if (onLog) onLog(`B 站弹幕：${message.slice(0, 80)}`, "error");
    } finally {
      setBusy(false);
    }
  };

  return h(
    "div",
    { style: { display: "flex", alignItems: "center", gap: "6px", flexWrap: "wrap" } },
    h("input", {
      type: "text",
      value: text,
      maxLength: 100,
      placeholder: "发一条弹幕（Enter 发送）",
      style: { ...S.input, flex: "1 1 240px", height: "32px" },
      onChange: (event) => setText(event.target.value),
      onKeyDown: (event) => {
        if (event.key === "Enter") send();
      },
    }),
    h(
      "select",
      {
        value: String(mode),
        style: { ...S.input, flex: "0 0 96px", height: "32px" },
        onChange: (event) => setMode(Number(event.target.value) || 1),
      },
      h("option", { value: "1" }, "滚动"),
      h("option", { value: "4" }, "底部"),
      h("option", { value: "5" }, "顶部"),
    ),
    h("input", {
      type: "color",
      value: color,
      title: "弹幕颜色",
      style: { width: "32px", height: "32px", padding: "0", border: "none", background: "transparent" },
      onChange: (event) => setColor(event.target.value || "#ffffff"),
    }),
    h("button", { type: "button", style: S.buttonSmall, disabled: busy, onClick: send }, busy ? "发送中…" : "发送"),
    note ? h("span", { style: { fontSize: "0.72rem", color: "var(--color-text-muted)" } }, note) : null,
  );
}

/* ───────────────────────── 进度条预览帧（雪碧图）───────────────────────── */

/**
 * 进度预览条：鼠标在条上移动时，用后端给的雪碧图裁一格显示。
 *
 * 后端 `/api/bili/preview` 已经把 `//i0.hdslb.com/…` 补成 https，并给出
 * `cols/rows/cell_w/cell_h/times[]`。这里只做三件事：
 * 1. 按 `ratio * duration` 在 `times` 里二分找最近的缩略图；
 * 2. 按下标算 `sheet = floor(i / (cols*rows))`、`col = i % cols`、`row = floor((i%area)/cols)`；
 * 3. 用 `<div>` 裁切 + `background-position` 显示那一格（不用 canvas，避免跨域污染）。
 *
 * `usable` 为假（没雪碧图/没秒数）时整块不渲染 —— 长视频 `index` 为空、受版权
 * 限制的片子也会空，这时静默隐藏比显示一条空条更好。
 */
function BiliPreviewStrip({ preview, duration, videoRef, chapters }) {
  const [hover, setHover] = useState(null); // {ratio, index}
  const sheets = (preview && Array.isArray(preview.sheets) && preview.sheets) || [];
  const times = (preview && Array.isArray(preview.times) && preview.times) || [];
  const cols = Number((preview && preview.cols) || 0) || 1;
  const rows = Number((preview && preview.rows) || 0) || 1;
  const cellW = Number((preview && preview.cell_w) || 0);
  const cellH = Number((preview && preview.cell_h) || 0);
  if (!preview || !preview.usable || !sheets.length || !times.length || !duration) return null;

  // 章节刻度：`from` 落在 (0, duration) 之间才画线（0 秒那条在左端点，画了也看不出）。
  const marks = (Array.isArray(chapters) ? chapters : []).filter(
    (ch) => Number(ch.from) > 0 && Number(ch.from) < Number(duration),
  );

  const area = cols * rows;
  // times 单调递增（实测就是），用二分找最近的一格。
  const nearest = (seconds) => {
    let lo = 0;
    let hi = times.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (times[mid] < seconds) lo = mid + 1;
      else hi = mid;
    }
    if (lo > 0 && Math.abs(times[lo - 1] - seconds) <= Math.abs(times[lo] - seconds)) return lo - 1;
    return lo;
  };

  const cell = hover ? { index: hover.index, at: times[hover.index] } : null;
  const sheetIndex = cell ? Math.floor(cell.index / area) : 0;
  const inSheet = cell ? cell.index % area : 0;
  const col = inSheet % cols;
  const row = Math.floor(inSheet / cols);
  const sheet = sheets[Math.min(sheetIndex, sheets.length - 1)];

  return h(
    "div",
    { style: { position: "relative" } },
    cell && sheet
      ? h(
          "div",
          {
            style: {
              position: "absolute",
              bottom: "calc(100% + 6px)",
              left: `calc(${(hover.ratio * 100).toFixed(2)}% - 80px)`,
              width: `${cellW}px`,
              height: `${cellH}px`,
              maxWidth: "180px",
              borderRadius: "8px",
              border: "1px solid var(--color-border)",
              backgroundImage: `url(${sheet})`,
              backgroundPosition: `-${col * cellW}px -${row * cellH}px`,
              backgroundSize: `${cols * cellW}px ${rows * cellH}px`,
              backgroundRepeat: "no-repeat",
              backgroundColor: "var(--color-surface-solid)",
              boxShadow: "0 6px 20px rgba(0,0,0,0.35)",
              pointerEvents: "none",
              zIndex: 5,
            },
          },
          h(
            "span",
            {
              style: {
                position: "absolute",
                right: "4px",
                bottom: "2px",
                padding: "0 4px",
                borderRadius: "4px",
                background: "rgba(0,0,0,0.65)",
                color: "#fff",
                fontSize: "0.66rem",
              },
            },
            clockText(cell.at),
          ),
        )
      : null,
    h("div", {
      style: { height: "28px", display: "flex", alignItems: "center", gap: "8px", cursor: "crosshair" },
      onMouseMove: (event) => {
        const box = event.currentTarget.getBoundingClientRect();
        const ratio = Math.min(1, Math.max(0, (event.clientX - box.left) / Math.max(1, box.width)));
        setHover({ ratio, index: nearest(ratio * Number(duration)) });
      },
      onMouseLeave: () => setHover(null),
      // 点一下直接跳到该位置（预览条不只是看图）。
      onClick: (event) => {
        const el = videoRef.current;
        if (!el) return;
        const box = event.currentTarget.getBoundingClientRect();
        const ratio = Math.min(1, Math.max(0, (event.clientX - box.left) / Math.max(1, box.width)));
        try {
          el.currentTime = ratio * Number(duration);
        } catch {
          /* 未加载完时浏览器可能拒绝 seek，忽略 */
        }
        setHover(null);
      },
    },
    h(
      "div",
      { style: { flex: "1 1 auto", height: "4px", borderRadius: "999px", background: "var(--color-border)", position: "relative" } },
      hover
        ? h("div", {
            style: {
              position: "absolute",
              left: "0",
              top: "0",
              bottom: "0",
              width: `${hover.ratio * 100}%`,
              borderRadius: "999px",
              background: "var(--color-accent)",
            },
          })
        : null,
      // 章节分界：一条 2px 竖线。没有文案，只在 hover 时由下面的 title 提示。
      marks.map((ch) =>
        h("div", {
          key: `ch-${ch.from}`,
          title: ch.content,
          style: {
            position: "absolute",
            left: `${(Number(ch.from) / Number(duration)) * 100}%`,
            top: "-2px",
            bottom: "-2px",
            width: "2px",
            marginLeft: "-1px",
            borderRadius: "1px",
            background: "var(--color-text-muted)",
            opacity: 0.8,
          },
        }),
      ),
    ),
    h("span", { style: { fontSize: "0.68rem", color: "var(--color-text-muted)", fontVariantNumeric: "tabular-nums" } }, `${times.length} 帧预览`)),
  );
}

/* ───────────────────── B 站 UP 名片 + 收藏夹浏览（访客可用的只读两块）───────────────────── */

/**
 * UP 主名片 + 他的公开收藏夹。
 *
 * 数据来自三个**只读**接口（实测访客都能打）：
 * - `/api/bili/user_card`：脸/签名/等级/认证/粉丝数；
 * - `/api/bili/fav_folders`（带 `up_mid`）：公开收藏夹列表；
 * - `/api/bili/fav_resources`：点开某个夹子后的内容，可翻页。
 *
 * 收藏夹点开后用 `BiliGrid` 复用卡片渲染，点卡片直接进内置播放页。
 */
function BiliSpaceHeader({ mid, onOpen, onLog }) {
  const [card, setCard] = useState(null);
  const [cardError, setCardError] = useState("");
  const [folders, setFolders] = useState([]);
  const [folder, setFolder] = useState(0);
  const [res, setRes] = useState({ title: "", videos: [], page: 1, hasMore: false, total: 0, busy: false, error: "" });
  const seq = useRef(0);
  const resSeq = useRef(0);

  useEffect(() => {
    const mine = ++seq.current;
    setCard(null);
    setCardError("");
    setFolders([]);
    setFolder(0);
    setRes({ title: "", videos: [], page: 1, hasMore: false, total: 0, busy: false, error: "" });
    if (!mid) return undefined;
    postJson("/api/bili/user_card", { mid: Number(mid) || 0 })
      .then((data) => {
        if (mine === seq.current) setCard(data);
      })
      .catch((err) => {
        if (mine === seq.current) setCardError(err && err.message ? err.message : String(err));
      });
    // 收藏夹列表失败不算错（很多 UP 关掉了公开收藏夹）。
    postJson("/api/bili/fav_folders", { up_mid: String(mid) })
      .then((data) => {
        if (mine !== seq.current) return;
        const list = Array.isArray(data.folders) ? data.folders : [];
        setFolders(list);
        if (onLog) onLog(`B 站 UP ${mid}：${list.length} 个收藏夹`, "info");
      })
      .catch(() => {
        if (mine === seq.current) setFolders([]);
      });
    return () => {
      seq.current += 1;
    };
  }, [mid, onLog]);

  const loadFolder = useCallback(
    async (mediaId, page, append) => {
      if (!mediaId) return;
      const mine = ++resSeq.current;
      setRes((prev) => ({ ...prev, busy: true, error: "" }));
      try {
        const data = await postJson("/api/bili/fav_resources", { media_id: mediaId, page });
        if (mine !== resSeq.current) return;
        const list = Array.isArray(data.videos) ? data.videos : [];
        setRes((prev) => ({
          title: String(data.title || ""),
          videos: append ? prev.videos.concat(list) : list,
          page,
          hasMore: Boolean(data.has_more) && list.length > 0,
          total: Number(data.total) || 0,
          busy: false,
          error: "",
        }));
        if (onLog) onLog(`B 站收藏夹「${data.title || mediaId}」：${list.length} 条`, "info");
      } catch (err) {
        if (mine !== resSeq.current) return;
        setRes((prev) => ({ ...prev, busy: false, error: err && err.message ? err.message : String(err) }));
      }
    },
    [onLog],
  );

  const pick = (mediaId) => {
    if (mediaId === folder) {
      setFolder(0);
      setRes({ title: "", videos: [], page: 1, hasMore: false, total: 0, busy: false, error: "" });
      return;
    }
    setFolder(mediaId);
    loadFolder(mediaId, 1, false);
  };

  const stats = card
    ? [
        `${formatCount(card.followers)} 粉丝`,
        `${formatCount(card.archive_count)} 投稿`,
        `${formatCount(card.likes)} 获赞`,
        card.level ? `Lv${card.level}` : "",
      ].filter(Boolean)
    : [];

  return h(
    "div",
    { style: { marginBottom: "18px" } },
    cardError ? h("div", { style: S.error }, cardError) : null,
    card
      ? h(
          "div",
          { style: S.panel },
          h(
            "div",
            { style: { display: "flex", gap: "10px", alignItems: "center" } },
            card.avatar
              ? h("img", { src: mediaUrl(card.avatar, "image"), alt: "", style: { ...S.avatar, width: "42px", height: "42px" } })
              : null,
            h(
              "div",
              { style: { display: "flex", flexDirection: "column", gap: "3px", minWidth: 0 } },
              h(
                "div",
                { style: { display: "flex", alignItems: "center", gap: "6px", flexWrap: "wrap" } },
                h("span", { style: { fontWeight: 700, fontSize: "0.9rem", color: "var(--color-text)" } }, card.name || `mid ${mid}`),
                card.vip ? h("span", { style: S.chip }, "大会员") : null,
                card.official ? h("span", { style: S.chip }, card.official) : null,
              ),
              h("div", { style: { ...S.hint, padding: 0 } }, stats.join(" · ")),
              card.sign ? h("div", { style: { ...S.hint, padding: 0 } }, card.sign) : null,
            ),
          ),
          h(
            "div",
            { style: { display: "flex", gap: "6px", flexWrap: "wrap", marginTop: "10px" } },
            folders.length
              ? folders.map((f) =>
                  h(
                    TabButton,
                    { key: String(f.id), active: f.id === folder, onClick: () => pick(Number(f.id) || 0) },
                    `${f.title}（${formatCount(f.media_count)}）`,
                  ),
                )
              : h("span", { style: S.hint }, "这个 UP 没有公开收藏夹"),
            h(
              "button",
              { type: "button", style: S.buttonSmall, onClick: () => openExternal(`${BILI_BASE}/space/${mid}`) },
              "在浏览器打开空间",
            ),
          ),
        )
      : !cardError && mid
        ? h("div", { style: S.hint }, "正在加载 UP 名片…")
        : null,
    folder && (res.videos.length || res.busy || res.error)
      ? h(
          "div",
          { style: { marginTop: "12px" } },
          res.error ? h("div", { style: S.error }, res.error) : null,
          res.title
            ? h("div", { style: { ...S.panelTitle, margin: "4px 0 8px" } }, `${res.title}（${formatCount(res.total)}）`)
            : null,
          res.busy && !res.videos.length ? h("div", { style: S.hint }, "正在加载收藏夹…") : null,
          h(BiliGrid, {
            videos: res.videos,
            busy: res.busy,
            hasMore: res.hasMore,
            onOpen,
            onMore: () => loadFolder(folder, res.page + 1, true),
          }),
        )
      : null,
  );
}

/* ───────────────────── B 站播放页（内置播放 + 弹幕 + 评论）───────────────────── */

/**
 * 一条评语 + 楼中楼（UGC 播放页与番剧播放页共用）。
 *
 * 主评论接口自带 `preview_replies`（前几条），点「展开」再打
 * `/api/bili/reply_replies` 拿整层 —— 实测访客 `code:0`（主楼 326999607392 回 5 条、共 40）。
 * 只在用户点开时才请求，播放页默认不多打一次网络。
 */
function BiliCommentRow({ item, aid, pinned }) {
  const [subs, setSubs] = useState(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const previews = Array.isArray(item.preview_replies) ? item.preview_replies : [];
  const shown = subs === null ? previews : subs;
  const total = Number(item.reply_count) || 0;

  const loadSubs = useCallback(async () => {
    if (!aid || busy) return;
    setBusy(true);
    setErr("");
    try {
      const data = await postJson("/api/bili/reply_replies", {
        aid,
        root: Number(item.rpid) || 0,
        page: 1,
      });
      setSubs(Array.isArray(data.items) ? data.items : []);
    } catch (e) {
      setErr(e && e.message ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }, [aid, busy, item.rpid]);

  return h(
    "div",
    { style: S.commentRow },
    h(
      "div",
      { style: S.commentHead },
      pinned ? h("span", { style: S.chip }, "置顶") : null,
      h("span", { style: { fontWeight: 700, color: "var(--color-text-secondary)" } }, item.author || "匿名"),
      item.location ? h("span", null, `· ${item.location}`) : null,
      h("span", null, `· ${formatCount(item.likes)} 赞`),
    ),
    h("div", { style: S.commentBody }, item.message),
    shown.length
      ? h(
          "div",
          {
            style: {
              ...S.commentBody,
              color: "var(--color-text-muted)",
              paddingLeft: "10px",
              borderLeft: "2px solid var(--color-border)",
            },
          },
          shown.map((sub) => h("div", { key: String(sub.rpid) }, `${sub.author || "匿名"}：${sub.message}`)),
        )
      : null,
    err ? h("div", { style: { ...S.error, padding: 0, margin: "2px 0 0" } }, err) : null,
    subs === null && total > 0
      ? h(
          "button",
          { type: "button", style: S.buttonSmall, onClick: loadSubs, disabled: busy },
          busy ? "加载中…" : `展开 ${formatCount(total)} 条回复`,
        )
      : null,
    subs !== null
      ? h("button", { type: "button", style: S.buttonSmall, onClick: () => setSubs(null) }, "收起回复")
      : null,
  );
}

/** 一条弹幕从右边缘滑到左边缘用的秒数（B 站网页版约 8 秒）。 */
const DM_DURATION = 8;
/** 弹幕轨道数：每轨 24px，12 轨正好铺满 16:9 画面的上半部分。 */
const DM_LANES = 12;

/**
 * 弹幕引擎：**命令式**驱动，不进 React 的渲染循环。
 *
 * 为什么不 use state：`currentTime` 每秒变 60 次，用 `onTimeUpdate` + setState
 * 会让整个播放页每秒重渲数十次（评论区、相关推荐一起重渲）。这里只渲染一个
 * 空的容器 div，弹幕节点由 `requestAnimationFrame` 直接改 `transform`，
 * 一条弹幕的生命周期内 React 完全不参与。
 *
 * 处理了三种真实场景：
 * - **拖进度条**（前跳超过 5 秒 / 后跳 1 秒以上）：清屏并把游标重新定到 `t`，
 *   否则会把中间所有弹幕一次性倒出来；
 * - **开场涌出**：只补最近 1 秒内的弹幕，早于此的不补，避免一开播糊屏；
 * - **弹幕失败**：`items` 为空时容器就是空的，不影响视频播放。
 */
function useDanmaku(videoRef, boxRef, items, enabled) {
  useEffect(() => {
    const box = boxRef.current;
    if (!box || !enabled) return undefined;
    const live = new Map();
    let cursor = 0;
    let lane = 0;
    let last = -1;
    let seqNo = 0;
    let raf = 0;

    const clear = () => {
      for (const node of live.values()) node.el.remove();
      live.clear();
    };
    // 把游标定到「第一条 at >= t 的弹幕」。
    const seekTo = (t) => {
      clear();
      cursor = 0;
      while (cursor < items.length && items[cursor].at < t) cursor += 1;
    };
    const spawn = (item) => {
      const el = document.createElement("div");
      el.textContent = String(item.text || "");
      const color = Number(item.color);
      el.style.cssText = [
        "position:absolute",
        "left:0",
        "top:" + (6 + (lane % DM_LANES) * 24) + "px",
        "white-space:pre",
        "font-size:15px",
        "font-weight:700",
        "line-height:1.2",
        "pointer-events:none",
        "will-change:transform",
        "text-shadow:0 0 2px #000,0 0 2px #000",
        "color:#" + (Number.isFinite(color) && color >= 0 && color <= 0xffffff ? color : 0xffffff).toString(16).padStart(6, "0"),
      ].join(";");
      box.appendChild(el);
      lane += 1;
      seqNo += 1;
      live.set(seqNo, { el, at: Number(item.at) || 0, width: el.offsetWidth || 220 });
    };

    const tick = () => {
      const video = videoRef.current;
      const t = video && Number.isFinite(video.currentTime) ? video.currentTime : 0;
      if (t < last - 1 || t > last + 5) seekTo(t);
      if (t !== last) {
        while (cursor < items.length && items[cursor].at <= t) {
          if (t - items[cursor].at <= 1) spawn(items[cursor]);
          cursor += 1;
        }
        last = t;
      }
      const width = box.clientWidth || 0;
      for (const [key, node] of live) {
        const progress = (t - node.at) / DM_DURATION;
        if (progress < 0 || progress > 1.05) {
          node.el.remove();
          live.delete(key);
          continue;
        }
        // 从右边缘（x = width）走到完全移出左侧（x = -width）。
        node.el.style.transform = `translateX(${Math.round(width - progress * (width + node.width))}px)`;
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => {
      if (raf) cancelAnimationFrame(raf);
      clear();
    };
  }, [videoRef, boxRef, items, enabled]);
}

/** 秒数 → `mm:ss`（超过 1 小时用 `h:mm:ss`）。 */
function clockText(seconds) {
  const total = Math.max(0, Math.floor(Number(seconds) || 0));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const rest = String(total % 60).padStart(2, "0");
  if (hours > 0) return `${hours}:${String(minutes).padStart(2, "0")}:${rest}`;
  return `${minutes}:${rest}`;
}

/**
 * B 站播放页：视频 + 弹幕 + 评论 + 分 P/合集 + 相关推荐。
 *
 * 消费的接口：
 *   `/api/bili/video_detail`（未签名，访客可用）
 *   `/api/bili/playurl`      （`mode:"mp4"`：渐进式 MP4，`<video src>` 直接播）
 *   `/api/bili/danmaku`      （6 分钟一段的 protobuf 分片，后端已合并排序）
 *   `/api/bili/comments`     （未签名 `/x/v2/reply/main`，`pagination_str` 翻页）
 *   `/api/bili/related`
 *   `/api/bili/preview`      （进度条雪碧图 + 逐张秒数，见 `BiliPreviewStrip`）
 *   `/api/bili/tags`         （`view/detail/tag`，点标签去 B 站搜索页）
 *   `/api/bili/chapters`     （`player/v2` 的 view_points：进度条刻度 + 章节列表）
 *
 * 后四个（预览帧、标签）都是装饰信息：接口失败就静默不显示，不影响播放。
 *
 * ★ 为什么是 MP4 而不是 DASH：DASH 是「init 分片 + media 分片」的 fMP4，要靠
 * MSE 自己拼（`SourceBuffer` + `SegmentBase` 的字节区间），WebView2 里没有
 * 一个能省的前提。而 B 站对访客也下发 `fnval=1` 的渐进式 MP4（720P 上限），
 * 登录后 qn=80 直接回 1080P 单文件 —— 一个 `<video src>` + Range 就够，
 * 所以 `mode:"mp4"` 是内置播放器的默认路径。
 */
function BiliPlayer({ bvid, onBack, onLog, loggedIn: pageLoggedIn }) {
  const [curBvid, setCurBvid] = useState(bvid);
  const [detail, setDetail] = useState(null);
  const [play, setPlay] = useState(null);
  const [cid, setCid] = useState(0);
  const [qn, setQn] = useState(0);
  const [danmaku, setDanmaku] = useState([]);
  const [danmakuOn, setDanmakuOn] = useState(true);
  const [comments, setComments] = useState({ items: [], offset: "", hasMore: false, total: 0 });
  const [related, setRelated] = useState([]);
  const [tags, setTags] = useState([]);
  const [preview, setPreview] = useState(null);
  const [chapters, setChapters] = useState([]);
  // 当前播放线路下标：0 = 主线路，1.. = backup_urls 里的第 n 条。
  const [line, setLine] = useState(0);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const videoRef = useRef(null);
  const boxRef = useRef(null);
  useDanmaku(videoRef, boxRef, danmaku, danmakuOn);

  const fail = useCallback(
    (err) => {
      const message = err && err.message ? err.message : String(err);
      setError(message);
      if (onLog) onLog(`B 站播放：${message.slice(0, 80)}`, "error");
    },
    [onLog],
  );

  // 1) 详情（含 cid、分 P、合集）—— 换 bvid 就整页重来。
  useEffect(() => {
    let alive = true;
    setBusy(true);
    setError("");
    setNotice("");
    setDetail(null);
    setPlay(null);
    setDanmaku([]);
    setRelated([]);
    setComments({ items: [], offset: "", hasMore: false, total: 0 });
    setLine(0);
    postJson("/api/bili/video_detail", { bvid: curBvid })
      .then((data) => {
        if (!alive) return;
        const info = data.detail || null;
        const pages = (info && info.pages) || [];
        setDetail(info);
        setCid(Number(data.cid || (pages[0] && pages[0].cid) || 0));
        setQn(0);
        setBusy(false);
      })
      .catch((err) => {
        if (!alive) return;
        setBusy(false);
        fail(err);
      });
    return () => {
      alive = false;
    };
  }, [curBvid, fail]);

  // 2) 播放地址（换分 P / 换清晰度都重取）。
  useEffect(() => {
    if (!cid) return undefined;
    let alive = true;
    setPlay(null);
    const body = { bvid: curBvid, cid, mode: "mp4" };
    if (qn > 0) body.qn = qn;
    postJson("/api/bili/playurl", body)
      .then((data) => {
        if (alive) setPlay(data.play || null);
      })
      .catch((err) => {
        if (alive) fail(err);
      });
    return () => {
      alive = false;
    };
  }, [curBvid, cid, qn, fail]);

  // 3) 弹幕：失败不报错（没弹幕也能看）。
  useEffect(() => {
    if (!cid) return undefined;
    let alive = true;
    const duration = Number((detail && detail.video && detail.video.duration) || 0);
    postJson("/api/bili/danmaku", { cid, duration })
      .then((data) => {
        if (!alive) return;
        const list = Array.isArray(data.items) ? data.items : [];
        setDanmaku(list);
        if (onLog) onLog(`B 站弹幕：${list.length} 条（${data.segments || 1} 段）`, "info");
      })
      .catch(() => {
        if (alive) setDanmaku([]);
      });
    return () => {
      alive = false;
    };
  }, [cid, detail, onLog]);

  const aid = detail && detail.video ? Number(detail.video.aid) || 0 : 0;

  const loadComments = useCallback(
    async (offset, append) => {
      if (!aid) return;
      try {
        const data = await postJson("/api/bili/comments", { aid, offset: offset || "" });
        const list = Array.isArray(data.items) ? data.items : [];
        setComments((prev) => ({
          items: append ? prev.items.concat(list) : list,
          offset: String(data.next_offset || ""),
          hasMore: Boolean(data.has_more),
          total: Number(data.total) || 0,
        }));
      } catch (err) {
        fail(err);
      }
    },
    [aid, fail],
  );

  useEffect(() => {
    if (!aid) return;
    loadComments("", false);
    // 只在 aid 变化时重拉第一页。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [aid]);

  useEffect(() => {
    let alive = true;
    postJson("/api/bili/related", { bvid: curBvid })
      .then((data) => {
        if (alive) setRelated(Array.isArray(data.videos) ? data.videos.slice(0, 8) : []);
      })
      .catch(() => {
        if (alive) setRelated([]);
      });
    return () => {
      alive = false;
    };
  }, [curBvid]);

  // 6) 进度条预览帧 + 标签：都是「有就显示、没有就算了」的装饰信息，失败静默。
  useEffect(() => {
    if (!cid) return undefined;
    let alive = true;
    setPreview(null);
    postJson("/api/bili/preview", { bvid: curBvid, cid })
      .then((data) => {
        if (alive) setPreview(data.preview || null);
      })
      .catch(() => {
        if (alive) setPreview(null);
      });
    return () => {
      alive = false;
    };
  }, [curBvid, cid]);

  useEffect(() => {
    if (!curBvid) return undefined;
    let alive = true;
    setTags([]);
    postJson("/api/bili/tags", { bvid: curBvid })
      .then((data) => {
        if (alive) setTags(Array.isArray(data.tags) ? data.tags : []);
      })
      .catch(() => {
        if (alive) setTags([]);
      });
    return () => {
      alive = false;
    };
  }, [curBvid]);

  // 7) 章节看点：只给 aid+cid（实测只给 cid 会 -400）。没有章节的视频回空数组。
  useEffect(() => {
    if (!cid) return undefined;
    let alive = true;
    setChapters([]);
    postJson("/api/bili/chapters", { bvid: curBvid, aid, cid })
      .then((data) => {
        if (alive) setChapters(Array.isArray(data.chapters) ? data.chapters : []);
      })
      .catch(() => {
        if (alive) setChapters([]);
      });
    return () => {
      alive = false;
    };
  }, [curBvid, cid, aid]);

  const info = detail || {};
  const video = info.video || {};
  const pages = Array.isArray(info.pages) ? info.pages : [];
  const episodes = info.season && Array.isArray(info.season.episodes) ? info.season.episodes : [];
  const mp4 = play && play.mp4 ? play.mp4 : null;
  const canPlay = Boolean(mp4 && mp4.url);
  const accept = play && Array.isArray(play.accept) ? play.accept : [];

  // 主线路挂了换备份线路（B 站每条流都给 2-3 个 CDN 备份）。
  //
  // ★ 线路选择必须是**状态**（`line`），不能像以前那样直接写 `el.src`：
  // `<video>` 的 `src` 是 React 管的属性，`setNotice` 触发的重渲会把它刷回主线路，
  // 备份切换会被悄悄回滚（CDP 验证里就是这个现象）。这里只改状态，`key={src}`
  // 会让 React 换成新元素。
  const lines = useMemo(() => {
    const primary = (mp4 && mp4.url) || "";
    const backups = (mp4 && Array.isArray(mp4.backup_urls) && mp4.backup_urls) || [];
    return [primary, ...backups].filter((url) => url);
  }, [mp4]);
  const src = line < lines.length ? `/api/bili/stream?url=${encodeURIComponent(lines[line] || "")}` : "";

  const handleMediaError = useCallback(() => {
    if (line + 1 < lines.length) {
      setLine(line + 1);
      setNotice(`主线路不可用，已切到备份线路 ${line + 1}`);
      return;
    }
    setError("播放失败：所有线路都取不到数据（可能在别的地区被限）");
  }, [line, lines.length]);

  return h(
    "div",
    null,
    h(
      "div",
      { style: S.head },
      h("button", { type: "button", style: S.buttonGhost, onClick: onBack }, "← 返回列表"),
      h("div", { style: { ...S.title, marginRight: 0 } }, video.title || curBvid),
      accept.length > 1
        ? h(
            "select",
            {
              value: String(qn || (play && play.quality) || ""),
              style: { ...S.input, flex: "0 0 150px", minWidth: "130px", height: "32px" },
              onChange: (event) => setQn(Number(event.target.value) || 0),
            },
            accept.map((option) =>
              h(
                "option",
                { key: option.qn, value: String(option.qn) },
                `${option.label}${option.need_login ? "（登录解锁）" : ""}${option.need_vip ? "（大会员）" : ""}`,
              ),
            ),
          )
        : null,
      h(
        "button",
        {
          type: "button",
          style: S.buttonGhost,
          onClick: () => setDanmakuOn((prev) => !prev),
        },
        danmakuOn ? `弹幕 开（${danmaku.length}）` : "弹幕 关",
      ),
      h("button", { type: "button", style: S.buttonGhost, onClick: () => openExternal(`${BILI_BASE}/video/${curBvid}`) }, "在浏览器打开"),
    ),
    notice ? h("div", { style: { ...S.hint, padding: "0 0 10px" } }, notice) : null,
    error ? h("div", { style: S.error }, error) : null,
    h(
      "div",
      { style: S.stage },
      h(
        "div",
        { style: S.playerCol },
        h(
          "div",
          { style: S.playerBox, ref: boxRef },
          canPlay
            ? h("video", {
                key: src,
                ref: videoRef,
                style: S.video,
                src,
                poster: video.cover_url ? mediaUrl(video.cover_url, "image") : "",
                controls: true,
                autoPlay: true,
                playsInline: true,
                onError: handleMediaError,
              })
            : null,
          h("div", { style: S.dmLayer }),
        ),
        !canPlay
          ? h(
              "div",
              { style: S.hint },
              busy ? "正在取播放地址…" : play ? "这个视频没有可内置播放的 MP4 流（可能只有 DASH 或受版权限制），可以点右上角在浏览器打开。" : "没有拿到播放地址。",
            )
          : null,
        canPlay ? h(BiliPreviewStrip, { preview, duration: Number(video.duration) || 0, videoRef, chapters }) : null,
        canPlay
          ? h(BiliDmSender, { loggedIn: Boolean(pageLoggedIn), bvid: curBvid, cid, videoRef, onLog })
          : null,
        tags.length
          ? h(
              "div",
              { style: { ...S.epRow, gap: "6px" } },
              tags.map((tag) =>
                h(
                  "button",
                  {
                    key: String(tag.id || tag.name),
                    type: "button",
                    style: S.suggestChip,
                    title: "在 B 站搜这个标签",
                    onClick: () => openExternal(`https://search.bilibili.com/all?keyword=${encodeURIComponent(tag.name)}`),
                  },
                  `#${tag.name}`,
                ),
              ),
            )
          : null,
        chapters.length
          ? h(
              "div",
              { style: S.panel },
              h("div", { style: S.panelTitle }, `章节看点（${chapters.length}）`),
              h(
                "div",
                { style: S.epRow },
                chapters.map((ch) =>
                  h(
                    "button",
                    {
                      key: `ch-${ch.from}`,
                      type: "button",
                      style: S.buttonSmall,
                      title: `${clockText(ch.from)} - ${clockText(ch.to)}`,
                      onClick: () => {
                        const el = videoRef.current;
                        if (!el) return;
                        try {
                          el.currentTime = Number(ch.from) || 0;
                        } catch {
                          /* 未加载完时浏览器可能拒绝 seek，忽略 */
                        }
                      },
                    },
                    `${clockText(ch.from)} ${ch.content}`,
                  ),
                ),
              ),
            )
          : null,
        h(
          "div",
          { style: S.cardMeta },
          h("span", null, `${formatCount((video.statistics || {}).play)} 播放 · ${formatCount((video.statistics || {}).danmaku)} 弹幕`),
          video.duration ? h("span", null, `· ${clockText(video.duration)}`) : null,
          play && play.quality_label ? h("span", null, `· 当前 ${play.quality_label}`) : null,
        ),
        h(BiliInteractBar, {
          loggedIn: Boolean(pageLoggedIn),
          aid: Number(video.aid) || 0,
          bvid: curBvid,
          mid: Number((video.author || {}).mid) || 0,
          onLog,
        }),
        pages.length > 1
          ? h(
              "div",
              { style: S.panel },
              h("div", { style: S.panelTitle }, `分 P（${pages.length}）`),
              h(
                "div",
                { style: S.epRow },
                pages.map((page) =>
                  h(
                    "button",
                    {
                      key: page.cid,
                      type: "button",
                      style: page.cid === cid ? { ...S.buttonSmall, borderColor: "var(--color-accent)" } : S.buttonSmall,
                      onClick: () => setCid(Number(page.cid) || 0),
                    },
                    `P${page.index} ${page.part || ""}`.trim(),
                  ),
                ),
              ),
            )
          : null,
        episodes.length > 1
          ? h(
              "div",
              { style: S.panel },
              h("div", { style: S.panelTitle }, `合集：${info.season.title || ""}（${episodes.length}）`),
              h(
                "div",
                { style: S.epRow },
                episodes.map((ep) =>
                  h(
                    "button",
                    {
                      key: ep.bvid,
                      type: "button",
                      style: ep.bvid === curBvid ? { ...S.buttonSmall, borderColor: "var(--color-accent)" } : S.buttonSmall,
                      onClick: () => {
                        if (ep.bvid && ep.bvid !== curBvid) setCurBvid(ep.bvid);
                      },
                    },
                    ep.title || ep.bvid,
                  ),
                ),
              ),
            )
          : null,
        h(
          "div",
          null,
          h("div", { style: { ...S.panelTitle, margin: "4px 0 8px" } }, "相关推荐"),
          h(BiliGrid, {
            videos: related,
            busy: false,
            hasMore: false,
            onOpen: (item) => {
              if (item && item.bvid) setCurBvid(item.bvid);
            },
          }),
        ),
      ),
      h(
        "div",
        { style: S.sideCol },
        h(
          "div",
          { style: S.panel },
          h("div", { style: S.panelTitle }, `评论 ${comments.total ? `（${formatCount(comments.total)}）` : ""}`),
          comments.items.length
            ? comments.items.map((item) =>
                h(BiliCommentRow, { key: String(item.rpid), item, aid, pinned: item.pinned }),
              )
            : h("div", { style: S.hint }, aid ? "还没有评论" : "评论要等视频信息加载完"),
          comments.hasMore
            ? h(
                "button",
                {
                  type: "button",
                  style: S.buttonGhost,
                  onClick: () => loadComments(comments.offset, true),
                },
                "加载更多评论",
              )
            : null,
        ),
      ),
    ),
  );
}

/**
 * B 站面板：推荐 / 热门 / UP 主空间 + 扫码登录。
 *
 * 只消费 `/api/bili/*`。三件必须说清的事：
 *
 * 1. **登录是 passport 扫码**，不是抖音那套 WebView 采 Cookie。后端 `/api/bili/
 *    qr_generate` 直接回 `qr_svg`（data URI），这里只要贴出来 + 每 2 秒轮询。
 * 2. **未登录也能用**：推荐/热门/排行/搜索/空间都走访客态（buvid + WBI 签名）。空间完整
 *    投稿被风控时后端会降级到「置顶 + 合集」，回包带 `degraded`，这里要如实
 *    把提示显示出来，不能让用户以为那就是全部。
 * 3. **播放走内置播放页**（`BiliPlayer`）：后端 `playurl` 取渐进式 MP4，
 *    `danmaku` 给弹幕，`comments`/`related` 给侧栏。只有内置播放真播不了时才
 *    交回浏览器（见 `openExternal`）。
 */
function BiliPanel({ onLog }) {
  const [status, setStatus] = useState(null);
  const [sub, setSub] = useState("recommend");
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [mid, setMid] = useState("");
  const [feed, setFeed] = useState({ videos: [], page: 1, fresh: 1, busy: false, hasMore: true });
  const [qr, setQr] = useState(null);
  // 非空即在播放页（存 bvid）；返回列表时清空。
  const [playing, setPlaying] = useState("");
  const timer = useRef(0);
  const seq = useRef(0);

  const loadStatus = useCallback(async () => {
    try {
      const data = await getJson("/api/bili/status");
      setStatus(data);
    } catch {
      setStatus(null);
    }
  }, []);

  useEffect(() => {
    loadStatus();
    return () => {
      if (timer.current) window.clearInterval(timer.current);
    };
  }, [loadStatus]);

  const loadFeed = useCallback(
    async (which, page, fresh, append) => {
      const mine = ++seq.current;
      setFeed((prev) => ({ ...prev, busy: true }));
      setError("");
      setNotice("");
      try {
        let data;
        if (which === "popular") {
          data = await postJson("/api/bili/popular", { page });
        } else if (which === "space") {
          if (!mid.trim()) throw new Error("先填一个 UP 主 mid（主页地址里 /space/ 后面那串数字）");
          data = await postJson("/api/bili/space_videos", { mid: mid.trim(), page });
        } else {
          data = await postJson("/api/bili/recommend", { fresh_index: fresh });
        }
        if (mine !== seq.current) return;
        const list = Array.isArray(data.videos) ? data.videos : [];
        setFeed((prev) => ({
          videos: append ? prev.videos.concat(list) : list,
          page: which === "recommend" ? page : Number(data.page) || page,
          fresh: which === "recommend" ? (Number(data.fresh_index) || fresh) + 1 : prev.fresh,
          busy: false,
          hasMore: Boolean(data.has_more) && list.length > 0,
        }));
        // 后端降级时要明确告诉用户「这不是全部」。
        if (data.degraded && data.message) setNotice(data.message);
        if (onLog) onLog(`B 站 ${which}：${list.length} 条${data.degraded ? "（降级）" : ""}`, "info");
      } catch (err) {
        if (mine !== seq.current) return;
        setFeed((prev) => ({ ...prev, busy: false }));
        setError(err && err.message ? err.message : String(err));
      }
    },
    [mid, onLog],
  );

  useEffect(() => {
    // 搜索/排行/番剧是自带请求的子页，不归 `loadFeed` 管（切过去别白发推荐请求）。
    if (sub === "search" || sub === "rank" || sub === "bangumi") return;
    loadFeed(sub, 1, 1, false);
    // 只在切换子页时重拉；`mid` 由「查看」按钮显式触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sub]);

  /* ── 扫码登录 ── */

  const stopPolling = useCallback(() => {
    if (timer.current) {
      window.clearInterval(timer.current);
      timer.current = 0;
    }
  }, []);

  const startQr = useCallback(async () => {
    setError("");
    setNotice("");
    try {
      const data = await postJson("/api/bili/qr_generate", {});
      const key = String(data.key || "");
      if (!key) throw new Error("B 站没有下发二维码 key");
      setQr({ key, svg: String(data.qr_svg || ""), url: String(data.url || ""), state: "waiting_scan" });
      stopPolling();
      timer.current = window.setInterval(async () => {
        try {
          const poll = await postJson("/api/bili/qr_poll", { key });
          if (poll.logged_in) {
            stopPolling();
            setQr(null);
            await loadStatus();
            // 登录后 WBI key 会换，第一页重拉一次。
            //
            // ★ 顺序不能反：`loadFeed` 开头会 `setNotice("")` 清提示，先拉再写
            // 才能让「已登录」留在界面上（真机验证时就是被它清掉的）。
            if (sub !== "search" && sub !== "rank" && sub !== "bangumi") await loadFeed(sub, 1, 1, false);
            setNotice(`已登录 B 站（uid ${poll.mid || "?"}）`);
            return;
          }
          if (poll.state === "expired") {
            stopPolling();
            setQr(null);
            setError("二维码已过期，请重新获取");
            return;
          }
          if (poll.state) setQr((prev) => (prev ? { ...prev, state: poll.state } : prev));
        } catch (err) {
          stopPolling();
          setQr(null);
          setError(err && err.message ? err.message : String(err));
        }
      }, 2000);
    } catch (err) {
      setError(err && err.message ? err.message : String(err));
    }
  }, [loadFeed, loadStatus, stopPolling, sub]);

  const loggedIn = Boolean(status && status.logged_in);

  // 播放页：整块替换列表（不 early return —— hooks 已经全部在上面跑完了）。
  const body =
    playing && playing.length
      ? h(BiliPlayer, {
          key: playing,
          bvid: playing,
          onLog,
          loggedIn,
          onBack: () => setPlaying(""),
        })
      : h(
          "div",
          null,
          h(
            "div",
            { style: S.head },
            h(
              "span",
              { style: S.chip },
              loggedIn ? `已登录 B 站 · uid ${status.mid || "?"}` : "B 站：未登录（访客也能看推荐/热门）",
            ),
            loggedIn
              ? null
              : h("button", { type: "button", style: S.buttonGhost, onClick: startQr }, "扫码登录 B 站"),
            h(
              "button",
              {
                type: "button",
                style: S.buttonGhost,
                onClick: () => {
                  loadStatus();
                  if (sub !== "search" && sub !== "rank" && sub !== "bangumi") loadFeed(sub, 1, 1, false);
                },
              },
              "刷新",
            ),
          ),
          qr
            ? h(
                "div",
                { style: { ...S.userRow, flexDirection: "column", alignItems: "flex-start", gap: "8px" } },
                h("div", { style: { fontSize: "0.8rem", fontWeight: 700, color: "var(--color-text)" } }, "用 B 站 App 扫码登录"),
                qr.svg
                  ? h("img", { src: qr.svg, alt: "B 站登录二维码", width: 200, height: 200 })
                  : h("div", { style: S.hint }, "二维码渲染失败，可点下面的链接在浏览器里打开"),
                h(
                  "div",
                  { style: { fontSize: "0.72rem", color: "var(--color-text-muted)" } },
                  qr.state === "waiting_confirm" ? "已扫码，请在手机上确认" : qr.state === "waiting_scan" ? "等待扫码…" : qr.state,
                ),
                h(
                  "div",
                  { style: { display: "flex", gap: "8px" } },
                  qr.url ? h("button", { type: "button", style: S.buttonSmall, onClick: () => openExternal(qr.url) }, "在浏览器打开") : null,
                  h(
                    "button",
                    {
                      type: "button",
                      style: S.buttonSmall,
                      onClick: () => {
                        stopPolling();
                        setQr(null);
                      },
                    },
                    "取消",
                  ),
                ),
              )
            : null,
          h(
            "div",
            { style: S.tabs },
            h(TabButton, { active: sub === "recommend", onClick: () => setSub("recommend") }, "推荐"),
            h(TabButton, { active: sub === "popular", onClick: () => setSub("popular") }, "热门"),
            h(TabButton, { active: sub === "rank", onClick: () => setSub("rank") }, "排行"),
            h(TabButton, { active: sub === "bangumi", onClick: () => setSub("bangumi") }, "番剧"),
            h(TabButton, { active: sub === "search", onClick: () => setSub("search") }, "搜索"),
            h(TabButton, { active: sub === "space", onClick: () => setSub("space") }, "UP 主空间"),
          ),
          sub === "space"
            ? h(
                "form",
                {
                  style: S.head,
                  onSubmit: (event) => {
                    event.preventDefault();
                    loadFeed("space", 1, 1, false);
                  },
                },
                h("input", {
                  style: S.input,
                  placeholder: "UP 主 mid（主页 /space/ 后面那串数字）",
                  value: mid,
                  inputMode: "numeric",
                  onChange: (event) => setMid(event.target.value.replace(/[^\d]/g, "")),
                }),
                h("button", { type: "submit", style: S.button }, "查看"),
              )
            : null,
          notice ? h("div", { style: { ...S.hint, color: "var(--color-text-secondary)" } }, notice) : null,
          error ? h("div", { style: S.error }, error) : null,
          // UP 空间：名片 + 公开收藏夹（跟下面的投稿列表并列，互不干扰）。
          sub === "space" && mid
            ? h(BiliSpaceHeader, {
              mid,
              onLog,
              onOpen: (video) => {
                if (video && video.bvid) setPlaying(video.bvid);
              },
            })
            : null,
          // 点卡片开内置播放页；内置播不了时播放页里有「在浏览器打开」。
          sub === "search"
            ? h(BiliSearch, { onOpen: (video) => video && video.bvid && setPlaying(video.bvid), onLog })
            : sub === "rank"
              ? h(BiliRank, { onOpen: (video) => video && video.bvid && setPlaying(video.bvid), onLog })
              : sub === "bangumi"
                ? h(BiliBangumi, { onLog, loggedIn })
                : h(BiliGrid, {
                  videos: feed.videos,
                  busy: feed.busy,
                  hasMore: feed.hasMore,
                  onOpen: (video) => {
                    if (video && video.bvid) setPlaying(video.bvid);
                  },
                  onMore: () => loadFeed(sub, feed.page + 1, feed.fresh, true),
                }),
        );

  return h("div", null, body);
}

/* ────────────────────────────── 主视图 ────────────────────────────── */

const TABS = [
  { id: "hot", label: "热搜" },
  { id: "search", label: "搜索" },
  { id: "picks", label: "精选" },
  { id: "follow", label: "关注流" },
  { id: "friend", label: "朋友" },
  { id: "later", label: "稍后再看" },
  { id: "users", label: "达人" },
  // 第二个平台：B 站。接口在 `src/bili.rs`，纯 HTTP（WBI 签名），不走 WebView。
  { id: "bili", label: "B 站" },
];

export function DiscoverView() {
  const [tab, setTab] = useState("hot");
  const [keyword, setKeyword] = useState("");
  const [suggest, setSuggest] = useState([]);
  const [error, setError] = useState("");
  const [unread, setUnread] = useState(null);

  const [hot, setHot] = useState({ words: [], busy: false, loaded: false });
  const [search, setSearch] = useState({ videos: [], rooms: [], offset: 0, searchId: "", hasMore: false, busy: false, done: false });
  const [picks, setPicks] = useState({ tabs: [], tabId: 0, videos: [], refreshIndex: 1, hasMore: false, busy: false });
  const [follow, setFollow] = useState({ videos: [], rooms: [], cursor: 0, emptyPages: 0, hasMore: true, busy: false });
  const [friend, setFriend] = useState({ videos: [], rooms: [], cursor: 0, emptyPages: 0, hasMore: true, busy: false });
  const [later, setLater] = useState({ videos: [], rooms: [], offset: 0, hasMore: true, busy: false, loaded: false });
  const [users, setUsers] = useState({
    kind: "followings",
    list: [],
    offset: 0,
    maxTime: 0,
    sourceType: 0,
    hasMore: true,
    busy: false,
  });

  const [player, setPlayer] = useState(null);
  const suggestSeq = useRef(0);
  const searchSeq = useRef(0);

  const log = useCallback((message, level) => {
    try {
      useLogStore.getState().addLog(message, level || "info");
    } catch {
      /* 日志 store 不可用时静默：界面上的 error 区仍在 */
    }
  }, []);

  /** `need_verify` 统一处理：弹滑块验证窗，过关后自动重跑同一个动作。 */
  const handleVerify = useCallback((payload, retry) => {
    if (!payload || !payload.need_verify) return false;
    showVerifyDialog({
      verifyUrl: payload.verify_url || "https://www.douyin.com/",
      message: payload.message || "需要完成滑块验证后重试",
      title: "需要抖音验证",
      onResume: () => retry(),
    });
    setError(payload.message || "需要完成滑块验证后重试");
    log(payload.message || "需要完成滑块验证", "warning");
    return true;
  }, [log]);

  const openPlayer = useCallback((videos, index) => {
    if (!Array.isArray(videos) || !videos.length) return;
    const safe = Math.max(0, Math.min(Number(index) || 0, videos.length - 1));
    setPlayer({ videos, index: safe, key: `${videos[safe] && videos[safe].aweme_id}-${Date.now()}` });
  }, []);

  const openAuthor = useCallback((author) => {
    if (!author || !author.sec_uid) return;
    try {
      useUserStore.getState().openUser(author, { intent: "author" });
    } catch (err) {
      log(`打开主页失败：${String(err).slice(0, 60)}`, "error");
    }
  }, [log]);

  const openLiveRoom = useCallback((room) => {
    const rid = String((room && room.web_rid) || "").trim();
    if (!rid) return;
    // 直播视图自己管 activeRoom，跨视图切换只能走这条路：先把 web_rid 寄存到
    // window 上，再切视图；LiveView 挂载时读走并清空（见 live-view 的 useState 初值）。
    window.__bdPendingLiveRoom = rid;
    try {
      useAppStore.getState().setView("live");
    } catch {
      window.__bdPendingLiveRoom = "";
    }
  }, []);

  const downloadVideo = useCallback(async (video) => {
    const payload = downloadPayload(video);
    log(`开始下载：${(payload.desc || payload.aweme_id).slice(0, 30)}`, "info");
    try {
      const data = await postJson("/api/download_single_video", payload);
      log(`已加入下载队列（${data.task_id || payload.aweme_id}）`, "success");
    } catch (err) {
      const message = err && err.message ? err.message : String(err);
      setError(message);
      log(`下载失败：${message}`, "error");
    }
  }, [log]);

  /* ── 未读数 ── */

  const loadUnread = useCallback(async () => {
    try {
      const data = await getJson("/api/unread");
      setUnread(Number(data.count) || 0);
    } catch (err) {
      // 未读数只是装饰，失败不打扰用户（顶栏红点自己也会刷新）。
      setUnread(null);
    }
  }, []);

  useEffect(() => {
    loadUnread();
  }, [loadUnread]);

  /* ── 热搜 ── */

  const loadHot = useCallback(async () => {
    setHot((prev) => ({ ...prev, busy: true }));
    setError("");
    try {
      const data = await getJson("/api/hot_search");
      setHot({ words: Array.isArray(data.data) ? data.data : [], busy: false, loaded: true });
    } catch (err) {
      setHot((prev) => ({ ...prev, busy: false, loaded: true }));
      setError(err && err.message ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    if (tab === "hot" && !hot.loaded) loadHot();
  }, [tab, hot.loaded, loadHot]);

  /* ── 联想词 ── */

  useEffect(() => {
    const text = keyword.trim();
    if (text.length < 1) {
      setSuggest([]);
      return undefined;
    }
    const seq = ++suggestSeq.current;
    const timer = window.setTimeout(() => {
      getJson(`/api/suggest?keyword=${encodeURIComponent(text)}`)
        .then((data) => {
          if (seq !== suggestSeq.current) return;
          setSuggest(Array.isArray(data.data) ? data.data.slice(0, 10) : []);
        })
        .catch(() => {
          if (seq === suggestSeq.current) setSuggest([]);
        });
    }, 260);
    return () => window.clearTimeout(timer);
  }, [keyword]);

  /* ── 综合搜索 ── */
  //
  // ★ 2026-12-14：综合（`aweme_general`）比「视频」（`aweme_video_web`）更早被
  // 要求过滑块（参考实现 `SearchGeneralElseVideos` 实测结论）。所以综合一旦被
  // 验证/登录拦住，就标记为「暂不可用」并**直接**降级到视频通道重搜同一条，
  // 而不是把滑块弹窗糊到用户脸上；视频通道也拦住了才走原来的验证弹窗。

  const generalBlocked = useRef(false);

  const runSearch = useCallback(async (word, offset, searchId, append, chan) => {
    const text = String(word == null ? keyword : word).trim();
    if (!text) {
      setError("请输入搜索关键词");
      return;
    }
    const channel = chan || (generalBlocked.current ? "video" : "general");
    const seq = ++searchSeq.current;
    setSearch((prev) => ({ ...prev, busy: true }));
    setError("");
    try {
      const data = await postJson(
        channel === "video" ? "/api/search_video" : "/api/search_general",
        {
          keyword: text,
          offset: offset || 0,
          search_id: searchId || "",
        },
      );
      if (seq !== searchSeq.current) return;
      // 综合被拦 → 记住并降级，不弹窗。
      if (channel === "general" && data && (data.need_verify || data.need_login)) {
        generalBlocked.current = true;
        log("综合搜索被抖音拦下，改用视频搜索", "warning");
        return runSearch(text, offset, searchId, append, "video");
      }
      if (handleVerify(data, () => runSearch(text, offset, searchId, append, channel))) {
        setSearch((prev) => ({ ...prev, busy: false }));
        return;
      }
      const list = Array.isArray(data.videos) ? data.videos : [];
      const split = splitItems(list);
      setSearch((prev) => ({
        videos: append ? prev.videos.concat(split.videos) : split.videos,
        rooms: append ? prev.rooms.concat(split.rooms) : split.rooms,
        offset: Number(data.offset) || 0,
        searchId: String(data.search_id || ""),
        hasMore: Boolean(data.has_more),
        busy: false,
        done: true,
      }));
      log(`搜索「${text}」${channel === "video" ? "（视频）" : ""}：${list.length} 条`, "info");
    } catch (err) {
      if (seq !== searchSeq.current) return;
      const payload = err && err.payload;
      if (channel === "general" && payload && (payload.need_verify || payload.need_login)) {
        generalBlocked.current = true;
        log("综合搜索被抖音拦下，改用视频搜索", "warning");
        return runSearch(text, offset, searchId, append, "video");
      }
      if (handleVerify(payload, () => runSearch(text, offset, searchId, append, channel))) {
        setSearch((prev) => ({ ...prev, busy: false }));
        return;
      }
      setSearch((prev) => ({ ...prev, busy: false, done: true }));
      setError(err && err.message ? err.message : String(err));
    }
  }, [keyword, handleVerify, log]);

  const searchFor = useCallback((word) => {
    const text = String(word || "").trim();
    if (!text) return;
    setKeyword(text);
    setSuggest([]);
    setTab("search");
    runSearch(text, 0, "", false);
  }, [runSearch]);

  /* ── 精选 ── */

  const loadPicksTabs = useCallback(async () => {
    try {
      const data = await getJson("/api/picks_tabs");
      setPicks((prev) => ({ ...prev, tabs: Array.isArray(data.data) ? data.data : [] }));
    } catch {
      setPicks((prev) => ({ ...prev, tabs: [] }));
    }
  }, []);

  const loadPicks = useCallback(async (tabId, refreshIndex, append) => {
    setPicks((prev) => ({ ...prev, busy: true }));
    setError("");
    try {
      const data = await postJson("/api/picks", {
        tab: Number(tabId) || 0,
        refresh_index: Number(refreshIndex) || 1,
      });
      const split = splitItems(Array.isArray(data.videos) ? data.videos : []);
      setPicks((prev) => ({
        tabs: prev.tabs,
        tabId: Number(tabId) || 0,
        videos: append ? prev.videos.concat(split.videos) : split.videos,
        refreshIndex: Number(data.refresh_index) || (Number(refreshIndex) || 1) + 1,
        hasMore: Boolean(data.has_more),
        busy: false,
      }));
    } catch (err) {
      setPicks((prev) => ({ ...prev, busy: false }));
      setError(err && err.message ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    if (tab !== "picks") return;
    if (!picks.tabs.length) loadPicksTabs();
    if (!picks.videos.length && !picks.busy) loadPicks(picks.tabId, 1, false);
    // 只关心 tab 进入与首次数据缺失；busy 变化不该重跑。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab, picks.tabs.length, picks.videos.length]);

  /* ── 关注流 / 朋友流 ── */

  const loadFeed = useCallback(async (kind, cursor, emptyPages, append) => {
    const path = kind === "friend" ? "/api/friend_feed" : "/api/follow_feed";
    const setter = kind === "friend" ? setFriend : setFollow;
    setter((prev) => ({ ...prev, busy: true }));
    setError("");
    try {
      const data = await postJson(path, {
        cursor: Number(cursor) || 0,
        empty_pages: Number(emptyPages) || 0,
      });
      const split = splitItems(Array.isArray(data.videos) ? data.videos : []);
      setter((prev) => ({
        videos: append ? prev.videos.concat(split.videos) : split.videos,
        rooms: append ? prev.rooms.concat(split.rooms) : split.rooms,
        cursor: Number(data.cursor) || 0,
        emptyPages: Number(data.empty_pages) || 0,
        hasMore: Boolean(data.has_more),
        busy: false,
      }));
    } catch (err) {
      setter((prev) => ({ ...prev, busy: false }));
      setError(err && err.message ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    if (tab !== "follow" && tab !== "friend") return;
    const state = tab === "friend" ? friend : follow;
    if (state.videos.length || state.rooms.length || state.busy) return;
    // 空列表也可能合法（关注流间歇性回空包），但首次进入必须问一次。
    if (!state.hasMore) return;
    loadFeed(tab, 0, 0, false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab]);

  /* ── 稍后再看 ── */

  const loadLater = useCallback(async (offset, append) => {
    setLater((prev) => ({ ...prev, busy: true }));
    setError("");
    try {
      const data = await postJson("/api/watch_later", { offset: Number(offset) || 0 });
      const split = splitItems(Array.isArray(data.videos) ? data.videos : []);
      setLater((prev) => ({
        videos: append ? prev.videos.concat(split.videos) : split.videos,
        rooms: [],
        offset: Number(data.offset) || 0,
        hasMore: Boolean(data.has_more),
        busy: false,
        loaded: true,
      }));
    } catch (err) {
      setLater((prev) => ({ ...prev, busy: false }));
      setError(err && err.message ? err.message : String(err));
    }
  }, []);

  useEffect(() => {
    if (tab !== "later") return;
    if (later.loaded || later.busy) return;
    loadLater(0, false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab]);

  /* ── 关注 / 粉丝 ── */

  const loadUsers = useCallback(async (kind, offset, maxTime, sourceType, append) => {
    const path = kind === "followers" ? "/api/followers" : "/api/following";
    setUsers((prev) => ({ ...prev, busy: true }));
    setError("");
    try {
      const body = { offset: Number(offset) || 0 };
      if (kind === "followers") {
        // ★ 粉丝列表翻页靠 `max_time`（上一轮的 `min_time`），`offset` 恒 0；
        // 第一页之后 `source_type` 固定 1（后端已经按参考项目算好了 —— 首次调用
        // 传 0 也无妨：后端 `int_of(payload,"source_type", 默认2/4)` 会把 0 读成 0
        // 而不是默认值，所以这里第一页干脆不传这个键）。
        body.offset = 0;
        if (Number(maxTime) > 0) body.max_time = Number(maxTime);
        if (Number(sourceType) > 0) body.source_type = Number(sourceType);
      }
      const data = await postJson(path, body);
      const list = Array.isArray(data.users) ? data.users : [];
      setUsers((prev) => ({
        kind,
        list: append ? prev.list.concat(list) : list,
        offset: Number(data.offset) || 0,
        maxTime: Number(data.max_time) || 0,
        sourceType: Number(data.source_type) || 0,
        hasMore: Boolean(data.has_more),
        busy: false,
      }));
    } catch (err) {
      setUsers((prev) => ({ ...prev, busy: false }));
      setError(err && err.message ? err.message : String(err));
    }
  }, []);

  const switchUsersKind = useCallback((kind) => {
    if (users.kind === kind && users.list.length) return;
    setUsers({ kind, list: [], offset: 0, maxTime: 0, sourceType: 0, hasMore: true, busy: false });
    loadUsers(kind, 0, 0, 0, false);
  }, [users.kind, users.list.length, loadUsers]);

  useEffect(() => {
    if (tab !== "users") return;
    if (users.list.length || users.busy) return;
    loadUsers(users.kind, 0, 0, 0, false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab]);

  /* ── 渲染 ── */

  const renderGrid = (videos, rooms, onLoadMore, hasMore, busy) =>
    h(
      "div",
      null,
      rooms.length
        ? h(
            "div",
            { style: S.grid, marginBottom: "14px" },
            rooms.map((room) => h(LiveCard, { key: room.web_rid, room, onOpen: openLiveRoom })),
          )
        : null,
      videos.length
        ? h(
            "div",
            { style: S.grid },
            videos.map((video, index) =>
              h(VideoCard, {
                key: video.aweme_id,
                video,
                onOpen: () => openPlayer(videos, index),
                onDownload: downloadVideo,
                onAuthor: openAuthor,
              }),
            ),
          )
        : !rooms.length && !busy
          ? h("div", { style: S.hint }, "这里还没有内容")
          : null,
      hasMore
        ? h(
            "div",
            { style: S.footer },
            h(
              "button",
              {
                type: "button",
                style: S.buttonGhost,
                disabled: busy,
                onClick: () => {
                  if (!busy) onLoadMore();
                },
              },
              busy ? "正在加载…" : "加载更多",
            ),
          )
        : null,
    );

  let body = null;

  if (tab === "hot") {
    body = h(
      "div",
      null,
      h(
        "div",
        { style: S.hotList },
        hot.words.map((item, index) =>
          h(
            "div",
            { key: `${item.word}-${index}`, style: S.hotRow, onClick: () => searchFor(item.word) },
            h("span", { style: S.hotIndex }, String(index + 1)),
            h("span", { style: S.hotWord }, item.word),
            h("span", { style: S.hotValue }, formatCount(item.hot_value)),
          ),
        ),
      ),
      hot.busy ? h("div", { style: S.hint }, "正在刷新热搜…") : null,
      !hot.busy && hot.loaded && !hot.words.length ? h("div", { style: S.hint }, "热搜为空（Cookie 可能已过期）") : null,
    );
  } else if (tab === "search") {
    body = h(
      "div",
      null,
      search.busy && !search.videos.length ? h("div", { style: S.hint }, "正在搜索…") : null,
      !search.done && !search.busy ? h("div", { style: S.hint }, "输入关键词搜索，或回「热搜」点一个词") : null,
      renderGrid(search.videos, search.rooms, () => runSearch(keyword, search.offset, search.searchId, true), search.hasMore, search.busy),
    );
  } else if (tab === "picks") {
    body = h(
      "div",
      null,
      h(
        "div",
        { style: S.tabs },
        picks.tabs.map((item) =>
          h(
            TabButton,
            {
              key: String(item.id),
              active: Number(item.id) === picks.tabId,
              onClick: () => loadPicks(item.id, 1, false),
            },
            item.name,
          ),
        ),
        h(
          "button",
          {
            type: "button",
            style: S.buttonSmall,
            disabled: picks.busy,
            onClick: () => loadPicks(picks.tabId, picks.refreshIndex, false),
          },
          picks.busy ? "刷新中…" : "换一批",
        ),
      ),
      picks.busy && !picks.videos.length ? h("div", { style: S.hint }, "正在加载精选…") : null,
      renderGrid(picks.videos, [], () => loadPicks(picks.tabId, picks.refreshIndex, true), picks.hasMore, picks.busy),
    );
  } else if (tab === "follow" || tab === "friend") {
    const state = tab === "friend" ? friend : follow;
    body = h(
      "div",
      null,
      state.busy && !state.videos.length && !state.rooms.length ? h("div", { style: S.hint }, "正在加载…") : null,
      renderGrid(
        state.videos,
        state.rooms,
        () => loadFeed(tab, state.cursor, state.emptyPages, true),
        state.hasMore,
        state.busy,
      ),
    );
  } else if (tab === "later") {
    body = h(
      "div",
      null,
      later.busy && !later.videos.length ? h("div", { style: S.hint }, "正在加载稍后再看…") : null,
      renderGrid(later.videos, [], () => loadLater(later.offset, true), later.hasMore, later.busy),
    );
  } else if (tab === "users") {
    body = h(
      "div",
      null,
      h(
        "div",
        { style: S.tabs },
        h(TabButton, { active: users.kind === "followings", onClick: () => switchUsersKind("followings") }, "我的关注"),
        h(TabButton, { active: users.kind === "followers", onClick: () => switchUsersKind("followers") }, "我的粉丝"),
      ),
      users.busy && !users.list.length ? h("div", { style: S.hint }, "正在加载…") : null,
      users.list.length
        ? h(
            "div",
            { style: S.hotList },
            users.list.map((user) =>
              h(
                "div",
                { key: user.sec_uid || user.uid, style: S.userRow },
                user.avatar_thumb
                  ? h("img", { src: mediaUrl(user.avatar_thumb, "image"), alt: "", style: S.userAvatar })
                  : h("div", { style: S.userAvatar }),
                h(
                  "div",
                  { style: { minWidth: 0, flex: "1 1 auto" } },
                  h(
                    "div",
                    { style: { fontSize: "0.85rem", fontWeight: 700, color: "var(--color-text)" } },
                    user.nickname || user.unique_id || "未知用户",
                    user.live ? h("span", { style: { ...S.chip, marginLeft: "8px", height: "20px" } }, "直播中") : null,
                  ),
                  h(
                    "div",
                    { style: { fontSize: "0.72rem", color: "var(--color-text-muted)", marginTop: "2px" } },
                    `${formatCount(user.follower_count)} 粉丝 · ${formatCount(user.aweme_count)} 作品`,
                    user.signature ? ` · ${String(user.signature).slice(0, 28)}` : "",
                  ),
                ),
                h(
                  "div",
                  { style: { display: "flex", gap: "6px", flexShrink: 0 } },
                  user.live
                    ? h(
                        "button",
                        {
                          type: "button",
                          style: S.buttonSmall,
                          onClick: () => openLiveRoom({ web_rid: user.live.web_rid || (user.live.room && user.live.room.web_rid) }),
                        },
                        "进直播间",
                      )
                    : null,
                  h(
                    "button",
                    { type: "button", style: S.buttonSmall, onClick: () => openAuthor(user) },
                    "主页",
                  ),
                ),
              ),
            ),
          )
        : !users.busy
          ? h("div", { style: S.hint }, users.kind === "followers" ? "还没有粉丝" : "还没有关注任何人")
          : null,
      users.hasMore && users.list.length
        ? h(
            "div",
            { style: S.footer },
            h(
              "button",
              {
                type: "button",
                style: S.buttonGhost,
                disabled: users.busy,
                onClick: () => {
                  if (users.busy) return;
                  if (users.kind === "followers") loadUsers("followers", 0, users.maxTime, users.sourceType, true);
                  else loadUsers("followings", users.offset, 0, 0, true);
                },
              },
              users.busy ? "正在加载…" : "加载更多",
            ),
          )
        : null,
    );
  } else if (tab === "bili") {
    // 抖音的搜索框对 B 站没有意义，所以这个分支自己带控件（见 `BiliPanel`）。
    body = h(BiliPanel, { onLog: log });
  }

  return h(
    "div",
    { style: S.page },
    h(
      "div",
      { style: S.head },
      h("div", { style: S.title }, "发现"),
      unread != null ? h("span", { style: S.chip }, `未读消息 ${unread > 99 ? "99+" : unread}`) : null,
      h(
        "button",
        {
          type: "button",
          style: S.buttonGhost,
          onClick: () => {
            loadUnread();
            if (tab === "hot") loadHot();
            else if (tab === "picks") loadPicks(picks.tabId, 1, false);
            else if (tab === "follow") loadFeed("follow", 0, 0, false);
            else if (tab === "friend") loadFeed("friend", 0, 0, false);
            else if (tab === "later") loadLater(0, false);
            else if (tab === "users") loadUsers(users.kind, 0, 0, 0, false);
          },
        },
        "刷新",
      ),
    ),
    // 抖音的搜索框在 B 站分支里没用（那边有自己的 mid 输入），直接不渲染。
    tab === "bili"
      ? null
      : h(
      "form",
      {
        style: S.head,
        onSubmit: (event) => {
          event.preventDefault();
          searchFor(keyword);
        },
      },
      h("input", {
        style: S.input,
        placeholder: "搜索视频 / 关键词",
        value: keyword,
        onChange: (event) => setKeyword(event.target.value),
      }),
      h("button", { type: "submit", style: S.button }, "搜索"),
    ),
    suggest.length && tab !== "bili"
      ? h(
          "div",
          { style: S.suggestBox },
          suggest.map((word) =>
            h(
              "button",
              {
                key: word,
                type: "button",
                style: S.suggestChip,
                onClick: () => searchFor(word),
              },
              word,
            ),
          ),
        )
      : null,
    h(
      "div",
      { style: S.tabs },
      TABS.map((item) => h(TabButton, { key: item.id, active: tab === item.id, onClick: () => setTab(item.id) }, item.label)),
    ),
    error ? h("div", { style: S.error }, error) : null,
    body,
    player
      ? h(PlayerOverlay, {
          key: player.key,
          videos: player.videos,
          initialIndex: player.index,
          open: true,
          onClose: () => setPlayer(null),
          onDownload: downloadVideo,
          onAuthor: openAuthor,
          // ★ 播放器「相关推荐」(N) 里点到一条不在当前列表的片子时，它会回调
          // `onOpenWorks(videos, index)`。这里直接换一份播放列表重开浮层
          // （`key` 变了 → 播放器重挂载 → 落到那一集），比在浮层里再叠一个
          // 播放器干净；index 页的合集视图是叠第二个浮层，那是因为它要保住
          // 合集本身的进度，发现视图没有这个包袱。
          onOpenWorks: (videos, index) => openPlayer(videos, index),
        })
      : null,
  );
}

export default DiscoverView;
