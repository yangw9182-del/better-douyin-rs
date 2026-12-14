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

/* ────────────────────────────── 主视图 ────────────────────────────── */

const TABS = [
  { id: "hot", label: "热搜" },
  { id: "search", label: "搜索" },
  { id: "picks", label: "精选" },
  { id: "follow", label: "关注流" },
  { id: "friend", label: "朋友" },
  { id: "later", label: "稍后再看" },
  { id: "users", label: "达人" },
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
    h(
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
    suggest.length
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
