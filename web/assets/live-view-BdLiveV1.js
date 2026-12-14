/**
 * 直播视图（直播列表 / 直播间：播放器 + 弹幕 + 福袋）。
 *
 * ## 为什么这个文件是「手写、未压缩」的
 *
 * `web/assets` 里其它文件都是 `vite build` 的产物，再手工打了 7 项补丁（见
 * `tools/frontend_patch.py`）。这个文件是**直接手写**的 ES 模块：
 *   · 它不参与 `vite build`，所以不需要 JSX / TypeScript 工具链；
 *   · 用 `React.createElement` 的别名 `h` 写结构，读起来仍然清楚；
 *   · 依赖只有 `vendor-react-*.js`（React 本体）和后端 `/api/live_*`。
 *
 * 之所以敢手写而不是走构建：前端源码树在另一个仓库（`better-douyin-py/frontend`），
 * 那边的 `check-api-surface` 会逐函数比对两边 `tauri.ts` 的导出，往那边加接口会把
 * 一致性检查弄红；而 `web/assets` 已经有 26 KB 手工补丁这套既有机制，多一个手写
 * 模块是一致的做法 —— 只要 `frontend_patch.py` 的 extra_files 把它一起复制。
 *
 * ## 播放协议
 *
 * 抖音直播只给 HLS（`hls_pull_url` 一族）。Chromium 桌面版**原生不支持 HLS**，
 * 所以要用 hls.js。拉流地址带 `expire` 签名且校验 Referer，浏览器直连会被拒；
 * 后端 `/api/live_hls?url=` 会把播放列表逐行改写成回本机的相对地址并代取分片
 * （见 `src/live_api.rs` 的 `rewrite_playlist`），所以这里只要把
 * `hls.loadSource("/api/live_hls?url=" + encodeURIComponent(原始地址))` 交给它即可。
 */
import { r as React } from "./vendor-react-Df0kArD0.js";

const h = React.createElement;
const { useCallback, useEffect, useMemo, useRef, useState } = React;

// 相对**页面**（`http://127.0.0.1:39143/`）解析，不是相对本模块 —— 动态插入的
// `<script src>` 一律按 document base 走，所以必须写成 `./assets/...`。
const HLS_SCRIPT = "./assets/hls.light.min.js";

/* ────────────────────────────── 网络 ────────────────────────────── */

async function postJson(path, body) {
  const response = await fetch(path, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body || {}),
  });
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

async function getJson(path) {
  const response = await fetch(path, { credentials: "same-origin" });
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

/* ────────────────────────────── hls.js ────────────────────────────── */

let hlsLoading = null;

/** 按需加载 hls.js（`window.Hls`），重复调用共用同一个 Promise。 */
function loadHls() {
  if (typeof window === "undefined") return Promise.reject(new Error("无 window"));
  if (window.Hls) return Promise.resolve(window.Hls);
  if (hlsLoading) return hlsLoading;
  hlsLoading = new Promise((resolve, reject) => {
    const script = document.createElement("script");
    script.src = HLS_SCRIPT;
    script.async = true;
    script.onload = () => {
      if (window.Hls) resolve(window.Hls);
      else reject(new Error("hls.js 加载后没有挂到 window.Hls"));
    };
    script.onerror = () => reject(new Error("hls.js 加载失败（web/assets/hls.light.min.js 不存在？）"));
    document.head.appendChild(script);
  });
  // 失败后允许下次重试，不要把一个已拒绝的 Promise 永久缓存住。
  hlsLoading.catch(() => {
    hlsLoading = null;
  });
  return hlsLoading;
}

/** 把上游拉流地址包成本机转发地址（见文件头注释）。 */
export function relayStreamUrl(url) {
  const trimmed = String(url || "").trim();
  if (!trimmed) return "";
  return `/api/live_hls?url=${encodeURIComponent(trimmed)}`;
}

/* ────────────────────────────── 小工具 ────────────────────────────── */

function formatViewers(value) {
  const text = String(value || "").trim();
  if (!text) return "";
  // 上游可能直接给 "1.2万" 这种本地化字符串，也可能给纯数字。
  if (!/^\d+$/.test(text)) return text;
  const n = Number(text);
  if (!Number.isFinite(n)) return text;
  if (n >= 100000000) return `${(n / 100000000).toFixed(1)}亿`;
  if (n >= 10000) return `${(n / 10000).toFixed(1)}万`;
  return String(n);
}

function formatClock(seconds) {
  const n = Number(seconds);
  if (!Number.isFinite(n) || n <= 0) return "";
  const date = new Date(n * 1000);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (v) => String(v).padStart(2, "0");
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

function secondsLeft(drawAt) {
  const target = Number(drawAt);
  if (!Number.isFinite(target) || target <= 0) return 0;
  return Math.max(0, target - Math.floor(Date.now() / 1000));
}

/**
 * 只保留「有内容」的弹幕：礼物消息 text 为空但有 gift_count，纯徽章（进场提示）
 * 两样都没有 —— 全塞进列表会把真正的聊天淹没。
 */
export function visibleMessages(list) {
  if (!Array.isArray(list)) return [];
  return list.filter((item) => {
    if (!item || typeof item !== "object") return false;
    const text = String(item.text || "").trim();
    const gifts = Number(item.gift_count || 0);
    const hasLottery = item.lottery && String(item.lottery.id || "0") !== "0";
    return Boolean(text) || gifts > 0 || hasLottery;
  });
}

/* ────────────────────────────── 样式 ────────────────────────────── */

// 全部走主题变量（`--color-*`），深色/浅色都自动跟随，不引入新色板。
const S = {
  page: { padding: "24px" },
  head: { display: "flex", alignItems: "center", gap: "12px", marginBottom: "16px", flexWrap: "wrap" },
  input: {
    flex: "1 1 260px",
    minWidth: "180px",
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
    height: "34px",
    padding: "0 12px",
    borderRadius: "9px",
    border: "1px solid var(--color-border)",
    background: "transparent",
    color: "var(--color-text-secondary)",
    fontSize: "0.8rem",
    fontWeight: 600,
    cursor: "pointer",
  },
  tabs: { display: "flex", gap: "8px", flexWrap: "wrap", marginBottom: "16px" },
  grid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fill, minmax(210px, 1fr))",
    gap: "14px",
  },
  card: {
    borderRadius: "var(--radius-md)",
    overflow: "hidden",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-solid)",
    cursor: "pointer",
    transition: "transform 160ms var(--ease-spring), border-color 160ms",
  },
  cover: { position: "relative", aspectRatio: "16 / 10", background: "var(--color-surface-raised)" },
  coverImg: { width: "100%", height: "100%", objectFit: "cover", display: "block" },
  liveDot: {
    position: "absolute",
    left: "8px",
    top: "8px",
    display: "inline-flex",
    alignItems: "center",
    gap: "5px",
    padding: "2px 8px",
    borderRadius: "999px",
    background: "rgba(220, 38, 38, 0.92)",
    color: "#fff",
    fontSize: "0.68rem",
    fontWeight: 700,
  },
  viewers: {
    position: "absolute",
    right: "8px",
    bottom: "8px",
    padding: "1px 7px",
    borderRadius: "999px",
    background: "rgba(0,0,0,0.55)",
    color: "#fff",
    fontSize: "0.68rem",
    fontWeight: 600,
  },
  cardBody: { padding: "9px 10px 11px" },
  cardTitle: {
    fontSize: "0.82rem",
    fontWeight: 600,
    color: "var(--color-text)",
    lineHeight: 1.35,
    display: "-webkit-box",
    WebkitLineClamp: 2,
    WebkitBoxOrient: "vertical",
    overflow: "hidden",
  },
  cardAuthor: {
    marginTop: "6px",
    display: "flex",
    alignItems: "center",
    gap: "6px",
    fontSize: "0.75rem",
    color: "var(--color-text-muted)",
  },
  avatar: { width: "18px", height: "18px", borderRadius: "999px", objectFit: "cover" },
  stage: { display: "flex", gap: "16px", alignItems: "flex-start", flexWrap: "wrap" },
  playerBox: {
    flex: "1 1 560px",
    minWidth: "320px",
    position: "relative",
    borderRadius: "var(--radius-md)",
    overflow: "hidden",
    background: "#000",
  },
  video: { width: "100%", display: "block", aspectRatio: "16 / 9", background: "#000" },
  side: {
    flex: "0 0 320px",
    minWidth: "260px",
    display: "flex",
    flexDirection: "column",
    gap: "12px",
  },
  panel: {
    borderRadius: "var(--radius-md)",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-solid)",
    display: "flex",
    flexDirection: "column",
    minHeight: "180px",
  },
  panelHead: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    padding: "10px 12px",
    borderBottom: "1px solid var(--color-border)",
    fontSize: "0.8rem",
    fontWeight: 700,
    color: "var(--color-text)",
  },
  chatList: {
    height: "340px",
    overflowY: "auto",
    padding: "8px 10px",
    display: "flex",
    flexDirection: "column",
    gap: "6px",
    fontSize: "0.78rem",
    lineHeight: 1.45,
  },
  chatUser: { color: "var(--color-accent)", fontWeight: 700, marginRight: "6px" },
  chatGift: { color: "var(--color-warning)", fontWeight: 600 },
  composer: {
    borderTop: "1px solid var(--color-border)",
    padding: "8px 10px 9px",
    display: "flex",
    flexDirection: "column",
    gap: "5px",
  },
  composerRow: { display: "flex", gap: "6px", alignItems: "center" },
  composerMeta: { display: "flex", justifyContent: "space-between", alignItems: "center", gap: "8px" },
  giftWrap: { display: "flex", flexDirection: "column" },
  giftGrid: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fill, minmax(88px, 1fr))",
    gap: "6px",
    padding: "10px 10px 8px",
    maxHeight: "180px",
    overflowY: "auto",
  },
  giftItem: {
    display: "flex",
    flexDirection: "column",
    alignItems: "flex-start",
    gap: "2px",
    padding: "7px 9px",
    borderRadius: "9px",
    border: "1px solid var(--color-border)",
    background: "var(--color-surface-raised)",
    color: "var(--color-text)",
    fontSize: "0.74rem",
    cursor: "pointer",
    textAlign: "left",
  },
  giftPrice: { color: "var(--color-text-muted)", fontSize: "0.68rem" },
  giftConfirm: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "8px",
    margin: "0 10px 10px",
    padding: "8px 10px",
    borderRadius: "9px",
    border: "1px dashed var(--color-accent)",
    background: "var(--color-accent-soft)",
    fontSize: "0.76rem",
  },
  lottery: {
    padding: "12px",
    borderRadius: "var(--radius-md)",
    border: "1px dashed var(--color-warning)",
    background: "var(--color-warning-soft)",
    color: "var(--color-text)",
    fontSize: "0.8rem",
    lineHeight: 1.5,
  },
  hint: { color: "var(--color-text-muted)", fontSize: "0.8rem", padding: "8px 2px" },
  error: { color: "var(--color-danger)", fontSize: "0.8rem", padding: "8px 2px", whiteSpace: "pre-wrap" },
  overlay: {
    position: "absolute",
    inset: 0,
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    color: "#fff",
    fontSize: "0.85rem",
    background: "rgba(0,0,0,0.45)",
    textAlign: "center",
    padding: "16px",
  },
};

/* ────────────────────────────── 子组件 ────────────────────────────── */

function RoomCard({ room, onOpen }) {
  const cover = room.cover || "";
  return h(
    "div",
    {
      style: S.card,
      onClick: () => onOpen(room),
      title: room.title || room.author || "",
    },
    h(
      "div",
      { style: S.cover },
      cover
        ? h("img", {
            src: `/api/media/proxy?url=${encodeURIComponent(cover)}&media_type=image`,
            alt: room.author || "",
            loading: "lazy",
            style: S.coverImg,
            onError: (event) => {
              event.currentTarget.style.visibility = "hidden";
            },
          })
        : null,
      h("span", { style: S.liveDot }, "直播中"),
      room.viewers ? h("span", { style: S.viewers }, formatViewers(room.viewers)) : null,
    ),
    h(
      "div",
      { style: S.cardBody },
      h("div", { style: S.cardTitle }, room.title || room.author || "未命名直播"),
      h(
        "div",
        { style: S.cardAuthor },
        room.avatar
          ? h("img", {
              src: `/api/media/proxy?url=${encodeURIComponent(room.avatar)}&media_type=image`,
              alt: "",
              style: S.avatar,
              onError: (event) => {
                event.currentTarget.style.visibility = "hidden";
              },
            })
          : null,
        h("span", null, room.author || ""),
      ),
    ),
  );
}

/**
 * 播放器。`url` 变化时销毁重建 —— 切清晰度就是换一个 hls 实例，
 * 让旧实例继续跑会同时拉两条流，白吃带宽。
 */
function LivePlayer({ url, poster, onError }) {
  const videoRef = useRef(null);
  const hlsRef = useRef(null);
  const [state, setState] = useState("idle");

  useEffect(() => {
    const video = videoRef.current;
    if (!video || !url) return undefined;
    let cancelled = false;
    setState("loading");

    loadHls()
      .then((Hls) => {
        if (cancelled || !videoRef.current) return;
        if (Hls.isSupported && Hls.isSupported()) {
          const hls = new Hls({
            // 直播追帧：缓冲落后太多时直接丢到最新位置，别越播越延迟。
            lowLatencyMode: true,
            liveSyncDurationCount: 3,
            maxLiveSyncPlaybackRate: 1.5,
            manifestLoadingMaxRetry: 3,
            levelLoadingMaxRetry: 3,
            fragLoadingMaxRetry: 4,
          });
          hlsRef.current = hls;
          hls.on(Hls.Events.ERROR, (_event, data) => {
            if (!data) return;
            if (!data.fatal) return;
            setState("error");
            if (onError) onError(`拉流失败：${data.details || data.type || "未知"}`);
          });
          hls.on(Hls.Events.MANIFEST_PARSED, () => {
            setState("ready");
            video.play().catch(() => {
              // 自动播放被拒是正常的（没有用户手势），让用户自己点，不算错误。
            });
          });
          hls.loadSource(url);
          hls.attachMedia(video);
          return;
        }
        // 少数环境（比如带 HEVC 支持的打包浏览器）能原生播 HLS。
        if (video.canPlayType("application/vnd.apple.mpegurl")) {
          video.src = url;
          setState("ready");
          video.play().catch(() => {});
          return;
        }
        setState("error");
        if (onError) onError("当前环境既没有 hls.js 也不支持原生 HLS");
      })
      .catch((err) => {
        if (cancelled) return;
        setState("error");
        if (onError) onError(err.message || String(err));
      });

    return () => {
      cancelled = true;
      if (hlsRef.current) {
        hlsRef.current.destroy();
        hlsRef.current = null;
      }
      if (video) {
        video.removeAttribute("src");
        video.load();
      }
    };
  }, [url, onError]);

  return h(
    "div",
    { style: S.playerBox },
    h("video", {
      ref: videoRef,
      style: S.video,
      poster,
      controls: true,
      playsInline: true,
      muted: true,
    }),
    state === "loading" ? h("div", { style: S.overlay }, "正在连接直播流…") : null,
    state === "error" ? h("div", { style: S.overlay }, "直播流不可用，可换一条线路重试") : null,
  );
}

/** 弹幕面板：自动吸底（用户往上翻看历史时不打扰）。 */
function ChatPanel({ messages, status, footer }) {
  const listRef = useRef(null);
  const stickRef = useRef(true);

  useEffect(() => {
    const node = listRef.current;
    if (!node) return;
    if (stickRef.current) node.scrollTop = node.scrollHeight;
  }, [messages]);

  return h(
    "div",
    { style: S.panel },
    h(
      "div",
      { style: S.panelHead },
      h("span", null, "弹幕"),
      h("span", { style: { ...S.hint, padding: 0 } }, status || ""),
    ),
    h(
      "div",
      {
        ref: listRef,
        style: S.chatList,
        onScroll: (event) => {
          const node = event.currentTarget;
          stickRef.current = node.scrollHeight - node.scrollTop - node.clientHeight < 40;
        },
      },
      messages.length === 0
        ? h("div", { style: S.hint }, "还没有弹幕")
        : messages.map((item, index) =>
            h(
              "div",
              { key: String(item.id || index) },
              h("span", { style: S.chatUser }, item.user || "匿名"),
              h("span", null, item.text || ""),
              Number(item.gift_count || 0) > 0
                ? h(
                    "span",
                    { style: S.chatGift },
                    ` 送出礼物 ×${item.gift_count}`,
                  )
                : null,
            ),
          ),
    ),
    footer || null,
  );
}

/* ─────────────────────── 发弹幕 / 送礼（需要代理窗进直播间）─────────────────────── */

// 与后端 `LIVE_COMMENT_LIMIT` 一致；按**字符**算（`Array.from` 而不是 `.length`，
// 一个 emoji 是 2 个 UTF-16 码元、1 个字符）。
const LIVE_COMMENT_LIMIT = 50;

/**
 * 弹幕输入框。
 *
 * 这条请求要由 `live.douyin.com` 页面自己发出，后端会临时把动作代理窗导航进直播间，
 * 所以**第一次发送要等几秒**（页面加载）。这一点必须写进提示文案，否则用户会以为
 * 没点上而反复按回车。
 */
function ChatComposer({ webRid, roomId, onSent }) {
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const chars = Array.from(text).length;
  const over = chars > LIVE_COMMENT_LIMIT;

  const submit = useCallback(async () => {
    const value = text.trim();
    if (!value || busy || over) return;
    setBusy(true);
    setNote("");
    try {
      const data = await postJson("/api/live_comment", {
        web_rid: webRid,
        room_id: roomId,
        text: value,
      });
      setText("");
      setNote("已发出");
      if (typeof onSent === "function") onSent(data);
      window.setTimeout(() => setNote((prev) => (prev === "已发出" ? "" : prev)), 4000);
    } catch (err) {
      // 后端把「没收到确认」和「被禁言」区分开了，原样展示比笼统报错有用。
      setNote(err && err.message ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }, [text, busy, over, webRid, roomId, onSent]);

  return h(
    "div",
    { style: S.composer },
    h(
      "div",
      { style: S.composerRow },
      h("input", {
        value: text,
        placeholder: "发一条弹幕…（回车发送）",
        style: { ...S.input, flex: "1 1 auto", minWidth: "0", height: "34px" },
        onChange: (event) => setText(event.target.value),
        onKeyDown: (event) => {
          // 输入法选词时的回车是在确认候选，不能当成发送。
          if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent?.isComposing) {
            event.preventDefault();
            void submit();
          }
        },
      }),
      h(
        "button",
        {
          type: "button",
          style: { ...S.button, height: "34px", padding: "0 14px", opacity: busy ? 0.6 : 1 },
          disabled: busy || over,
          onClick: () => void submit(),
        },
        busy ? "发送中…" : "发送",
      ),
    ),
    h(
      "div",
      { style: S.composerMeta },
      h(
        "span",
        { style: { ...S.hint, padding: 0, fontSize: "0.68rem" } },
        note || (busy ? "正在打开直播间页面，稍等几秒…" : ""),
      ),
      h(
        "span",
        { style: { ...S.hint, padding: 0, fontSize: "0.68rem", color: over ? "var(--color-danger)" : undefined } },
        `${chars}/${LIVE_COMMENT_LIMIT}`,
      ),
    ),
  );
}

/**
 * 礼物面板：默认收起，点开才去读目录（读目录也要代理窗进直播间，不该自动触发）。
 *
 * 送礼是**不可逆**的操作，所以做成两步：点礼物 → 出现「确认送出 X（N 钻）」。
 * 后端还会再核对一次价格（页面可能已改价），对不上就拒绝并提示刷新。
 */
function GiftPanel({ webRid, roomId, ownerId }) {
  const [open, setOpen] = useState(false);
  const [gifts, setGifts] = useState([]);
  const [loading, setLoading] = useState(false);
  const [note, setNote] = useState("");
  const [picked, setPicked] = useState(null);
  const [sending, setSending] = useState(false);

  const load = useCallback(async () => {
    setLoading(true);
    setNote("");
    try {
      const data = await postJson("/api/live_gifts", { web_rid: webRid });
      const list = Array.isArray(data.data) ? data.data : [];
      setGifts(list);
      if (list.length === 0) setNote(data.message || "抖音暂未提供可送礼物");
    } catch (err) {
      setNote(err && err.message ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }, [webRid]);

  const toggle = useCallback(() => {
    setOpen((prev) => {
      const next = !prev;
      if (next && gifts.length === 0 && !loading) void load();
      return next;
    });
  }, [gifts.length, loading, load]);

  const send = useCallback(
    async (gift) => {
      if (!gift || sending) return;
      setSending(true);
      setNote("");
      try {
        const data = await postJson("/api/live_gift_send", {
          web_rid: webRid,
          room_id: roomId,
          owner_id: ownerId,
          gift_id: gift.id,
          price: gift.price,
          name: gift.name,
        });
        setPicked(null);
        setNote(data.message || `已送出 ${gift.name}`);
      } catch (err) {
        setNote(err && err.message ? err.message : String(err));
      } finally {
        setSending(false);
      }
    },
    [sending, webRid, roomId, ownerId],
  );

  if (!roomId) return null;

  return h(
    "div",
    { style: S.panel },
    h(
      "div",
      { style: S.panelHead },
      h("span", null, "礼物"),
      h(
        "button",
        { type: "button", style: S.buttonGhost, onClick: toggle },
        open ? "收起" : loading ? "加载中…" : "打开礼物栏",
      ),
    ),
    open
      ? h(
          "div",
          { style: S.giftWrap },
          gifts.length === 0
            ? h("div", { style: S.hint }, loading ? "正在读取礼物列表…" : "没有可送的礼物")
            : h(
                "div",
                { style: S.giftGrid },
                gifts.map((gift) =>
                  h(
                    "button",
                    {
                      type: "button",
                      key: String(gift.id),
                      style: {
                        ...S.giftItem,
                        ...(picked && picked.id === gift.id
                          ? { borderColor: "var(--color-accent)", background: "var(--color-accent-soft)" }
                          : {}),
                      },
                      onClick: () => setPicked((prev) => (prev && prev.id === gift.id ? null : gift)),
                    },
                    h("span", { style: { fontWeight: 600 } }, gift.name),
                    h("span", { style: S.giftPrice }, `${gift.price} 钻`),
                  ),
                ),
              ),
          picked
            ? h(
                "div",
                { style: S.giftConfirm },
                h("span", null, `送出「${picked.name}」？${picked.price} 钻`),
                h(
                  "div",
                  { style: { display: "flex", gap: "6px", flexShrink: 0 } },
                  h(
                    "button",
                    {
                      type: "button",
                      style: { ...S.button, height: "30px", padding: "0 12px", fontSize: "0.76rem" },
                      disabled: sending,
                      onClick: () => void send(picked),
                    },
                    sending ? "送出中…" : "确认送出",
                  ),
                  h(
                    "button",
                    {
                      type: "button",
                      style: S.buttonGhost,
                      disabled: sending,
                      onClick: () => setPicked(null),
                    },
                    "取消",
                  ),
                ),
              )
            : null,
          note
            ? h(
                "div",
                { style: { ...S.hint, padding: "0 12px 10px", whiteSpace: "pre-wrap" } },
                note,
              )
            : null,
        )
      : null,
  );
}

function LotteryPanel({ lottery }) {
  if (!lottery || String(lottery.id || "0") === "0") return null;
  const left = secondsLeft(lottery.draw_at);
  return h(
    "div",
    { style: S.lottery },
    h("div", { style: { fontWeight: 700 } }, "福袋进行中"),
    h("div", null, lottery.prize ? `奖品：${lottery.prize}` : "参与即可抽奖"),
    left > 0
      ? h("div", null, `开奖倒计时：${Math.floor(left / 60)} 分 ${left % 60} 秒`)
      : h("div", null, "即将开奖"),
  );
}

/* ────────────────────────────── 直播间 ────────────────────────────── */

function LiveRoom({ webRid, onBack }) {
  const [room, setRoom] = useState(null);
  const [error, setError] = useState("");
  const [messages, setMessages] = useState([]);
  const [lottery, setLottery] = useState(null);
  const [quality, setQuality] = useState("");
  const [playerError, setPlayerError] = useState("");

  // 1) 房间信息（拿 room_id 才能拉弹幕）。
  useEffect(() => {
    let cancelled = false;
    setRoom(null);
    setError("");
    setMessages([]);
    setLottery(null);
    setQuality("");
    setPlayerError("");
    postJson("/api/live_room", { web_rid: webRid })
      .then((data) => {
        if (cancelled) return;
        setRoom(data);
        const streams = Array.isArray(data.streams) ? data.streams : [];
        const preferred =
          streams.find((s) => s && s.h264 && s.url) ||
          streams.find((s) => s && s.url) ||
          null;
        setQuality(preferred ? preferred.name || "" : "");
      })
      .catch((err) => {
        if (!cancelled) setError(err.message || String(err));
      });
    return () => {
      cancelled = true;
    };
  }, [webRid]);

  const roomId = room && room.room_id ? String(room.room_id) : "";

  // 2) 弹幕轮询。后端按 room_id 存游标，这里只要反复打同一个接口。
  //    `wait_ms` 是后端给的建议间隔（上游没消息时会拉长），落在 800~6000ms。
  useEffect(() => {
    if (!roomId) return undefined;
    let stopped = false;
    let timer = 0;

    const tick = async () => {
      if (stopped) return;
      let delay = 2500;
      try {
        const data = await postJson("/api/live_messages", { web_rid: webRid, room_id: roomId });
        if (stopped) return;
        const incoming = visibleMessages(data.messages);
        if (incoming.length > 0) {
          setMessages((prev) => {
            // 只保留最近 200 条：直播弹幕量很大，留全量会让 DOM 越来越大。
            const next = prev.concat(incoming);
            return next.length > 200 ? next.slice(next.length - 200) : next;
          });
          const last = incoming[incoming.length - 1];
          if (last && last.lottery && String(last.lottery.id || "0") !== "0") {
            setLottery(last.lottery);
          }
        }
        const wait = Number(data.wait_ms);
        if (Number.isFinite(wait) && wait > 0) {
          delay = Math.min(6000, Math.max(800, wait));
        }
      } catch (err) {
        if (stopped) return;
        // 轮询失败不弹错（网络抖一下就满屏红字没法看），只在面板头上标一句。
        setError((prev) => prev || (err.message || String(err)));
        delay = 5000;
      }
      if (!stopped) timer = window.setTimeout(tick, delay);
    };

    timer = window.setTimeout(tick, 600);
    return () => {
      stopped = true;
      if (timer) window.clearTimeout(timer);
    };
  }, [roomId, webRid]);

  // 3) 福袋单独查一次（弹幕里不一定每轮都带）。
  useEffect(() => {
    if (!roomId) return undefined;
    let stopped = false;
    postJson("/api/live_lottery", { room_id: roomId, web_rid: webRid })
      .then((data) => {
        if (!stopped) setLottery(data && String(data.id || "0") !== "0" ? data : null);
      })
      .catch(() => {
        // 福袋接口失败就当没有福袋，不值得打扰用户。
      });
    return () => {
      stopped = true;
    };
  }, [roomId, webRid]);

  const streams = useMemo(() => (room && Array.isArray(room.streams) ? room.streams : []), [room]);
  const currentStream = useMemo(() => {
    if (streams.length === 0) return null;
    return streams.find((s) => (s.name || "") === quality) || streams[0];
  }, [streams, quality]);

  const streamUrl = useMemo(() => {
    if (!room) return "";
    // 优先当前选中档位；降级顺序：档位 → h264 → 默认。
    const candidates = [
      currentStream && currentStream.url,
      room.h264_hls,
      room.hls,
      currentStream && currentStream.flv,
    ];
    const picked = candidates.find((item) => typeof item === "string" && item.trim());
    return relayStreamUrl(picked || "");
  }, [room, currentStream]);

  const handleError = useCallback((text) => {
    setPlayerError(text);
  }, []);

  if (error && !room) {
    return h(
      "div",
      { style: S.page },
      h("div", { style: S.head }, h("button", { style: S.buttonGhost, onClick: onBack }, "← 返回")),
      h("div", { style: S.error }, error),
    );
  }

  if (!room) {
    return h(
      "div",
      { style: S.page },
      h("div", { style: S.head }, h("button", { style: S.buttonGhost, onClick: onBack }, "← 返回")),
      h("div", { style: S.hint }, "正在打开直播间…"),
    );
  }

  if (room.ended) {
    return h(
      "div",
      { style: S.page },
      h("div", { style: S.head }, h("button", { style: S.buttonGhost, onClick: onBack }, "← 返回")),
      h("div", { style: S.hint }, `${room.author || "主播"} 当前没有在播（可能已下播）`),
    );
  }

  return h(
    "div",
    { style: S.page },
    h(
      "div",
      { style: S.head },
      h("button", { style: S.buttonGhost, onClick: onBack }, "← 返回"),
      h(
        "div",
        { style: { minWidth: 0, flex: "1 1 auto" } },
        h("div", { style: { ...S.cardTitle, fontSize: "0.95rem" } }, room.title || room.author || "直播间"),
        h(
          "div",
          { style: { ...S.cardAuthor, marginTop: "4px" } },
          h("span", null, room.author || ""),
          room.viewers ? h("span", null, `· ${formatViewers(room.viewers)} 人在看`) : null,
          roomId ? h("span", null, `· 房间 ${roomId}`) : null,
        ),
      ),
      streams.length > 1
        ? h(
            "select",
            {
              value: quality,
              onChange: (event) => setQuality(event.target.value),
              style: { ...S.input, flex: "0 0 120px", minWidth: "110px" },
            },
            streams.map((item, index) =>
              h(
                "option",
                { key: `${item.sdk_key || item.name || index}`, value: item.name || "" },
                item.name || `档位 ${index + 1}`,
              ),
            ),
          )
        : null,
    ),
    h(
      "div",
      { style: S.stage },
      h(
        "div",
        { style: { flex: "1 1 560px", minWidth: "320px", display: "flex", flexDirection: "column", gap: "10px" } },
        h(LivePlayer, {
          url: streamUrl,
          poster: room.cover ? `/api/media/proxy?url=${encodeURIComponent(room.cover)}&media_type=image` : "",
          onError: handleError,
        }),
        playerError ? h("div", { style: S.error }, playerError) : null,
        h(LotteryPanel, { lottery }),
      ),
      h(
        "div",
        { style: S.side },
        h(ChatPanel, {
          messages,
          status: error ? "连接不稳定" : `${messages.length} 条`,
          footer: h(ChatComposer, { webRid, roomId, onSent: () => {} }),
        }),
        h(GiftPanel, {
          webRid,
          roomId,
          ownerId: room && room.owner_id ? String(room.owner_id) : "",
        }),
      ),
    ),
  );
}

/* ────────────────────────────── 直播首页 ────────────────────────────── */

const TABS = [
  { id: "home", label: "推荐" },
  { id: "follow", label: "关注" },
  { id: "search", label: "搜索" },
];

export function LiveView() {
  const [tab, setTab] = useState("home");
  const [rooms, setRooms] = useState([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  // ★ 跨视图跳转：发现视图（`discover-view-BdDiscV1.js`）点「进直播间」时先把
  // web_rid 寄存在 `window.__bdPendingLiveRoom` 再切到本视图。这里在首次渲染前
  // 读走并立刻清空 —— 不清空的话，下次进直播 tab 会莫名其妙又跳回同一个房间。
  const [activeRoom, setActiveRoom] = useState(() => {
    if (typeof window === "undefined") return "";
    const pending = String(window.__bdPendingLiveRoom || "").trim();
    window.__bdPendingLiveRoom = "";
    return pending;
  });
  const [categories, setCategories] = useState([]);
  const [categoryId, setCategoryId] = useState("");
  const [keyword, setKeyword] = useState("");
  const [offset, setOffset] = useState(0);
  const [hasMore, setHasMore] = useState(false);
  const [searchId, setSearchId] = useState("");
  const [shareText, setShareText] = useState("");
  const [shareBusy, setShareBusy] = useState(false);

  // 分类只需要拉一次；失败就用空表（后端本身也有内置默认值）。
  useEffect(() => {
    getJson("/api/live_categories")
      .then((data) => setCategories(Array.isArray(data.data) ? data.data : []))
      .catch(() => setCategories([]));
  }, []);

  const loadPage = useCallback(
    async (nextTab, nextOffset, nextCategory, nextKeyword, nextSearchId) => {
      setLoading(true);
      setError("");
      try {
        let data;
        if (nextTab === "follow") {
          data = await postJson("/api/follow_live", {});
          setRooms(Array.isArray(data.data) ? data.data : []);
          setHasMore(false);
          setOffset(0);
        } else if (nextTab === "search") {
          if (!nextKeyword) {
            setRooms([]);
            setHasMore(false);
            return;
          }
          data = await postJson("/api/search_live", {
            keyword: nextKeyword,
            offset: nextOffset,
            search_id: nextSearchId || "",
          });
          if (data.need_verify) {
            setError(data.message || "需要完成滑块验证后重试");
            setRooms([]);
            setHasMore(false);
            return;
          }
          const list = Array.isArray(data.rooms) ? data.rooms : [];
          setRooms((prev) => (nextOffset > 0 ? prev.concat(list) : list));
          setOffset(Number(data.offset) || 0);
          setHasMore(Boolean(data.has_more));
          setSearchId(String(data.search_id || ""));
        } else if (nextCategory) {
          const parent = categories.find((item) => (item.partition && item.partition.id_str) === nextCategory);
          const partitionType = parent && parent.partition ? parent.partition.type : 4;
          const firstChild = parent && Array.isArray(parent.sub_partition) ? parent.sub_partition[0] : null;
          data = await postJson("/api/live_partition_rooms", {
            partition_id: nextCategory,
            partition_type: partitionType,
            sub_partition_id: firstChild && firstChild.partition ? firstChild.partition.id_str : "",
            sub_partition_type: firstChild && firstChild.partition ? firstChild.partition.type : 1,
            offset: nextOffset,
            count: 15,
          });
          const list = Array.isArray(data.data) ? data.data : [];
          setRooms((prev) => (nextOffset > 0 ? prev.concat(list) : list));
          setOffset(Number(data.offset) || 0);
          setHasMore(Boolean(data.has_more));
        } else {
          data = await getJson("/api/live_home_rooms");
          setRooms(Array.isArray(data.data) ? data.data : []);
          setHasMore(Boolean(data.has_more));
          setOffset(0);
        }
      } catch (err) {
        setError(err.message || String(err));
        if (nextOffset === 0) setRooms([]);
      } finally {
        setLoading(false);
      }
    },
    [categories],
  );

  // 首页/关注/分类切换时重置列表；分类表到位后要重跑一次（第一次可能还没拉到）。
  useEffect(() => {
    if (tab !== "home" && tab !== "follow" && tab !== "search") return;
    if (tab === "search") return;
    loadPage(tab, 0, categoryId, "", "");
  }, [tab, categoryId, loadPage]);

  useEffect(() => {
    if (!categoryId) return;
    loadPage("category", 0, categoryId, "", "");
  }, [categoryId, loadPage]);

  if (activeRoom) {
    return h(LiveRoom, { webRid: activeRoom, onBack: () => setActiveRoom("") });
  }

  const openRoom = (room) => {
    const rid = String((room && (room.web_rid || room.webRid)) || "").trim();
    if (!rid) return;
    setActiveRoom(rid);
  };

  const handleShare = async () => {
    const text = shareText.trim();
    if (!text || shareBusy) return;
    setShareBusy(true);
    setError("");
    try {
      const data = await postJson("/api/live_share", { text });
      if (data.web_rid) {
        setShareText("");
        setActiveRoom(String(data.web_rid));
      }
    } catch (err) {
      setError(err.message || String(err));
    } finally {
      setShareBusy(false);
    }
  };

  return h(
    "div",
    { style: S.page },
    // 分享解析：手机上「分享 → 复制链接」得到的文案直接粘进来就能进房间。
    h(
      "div",
      { style: S.head },
      h("input", {
        style: S.input,
        placeholder: "粘贴直播分享文案/链接（live.douyin.com/123 或 v.douyin.com/…）",
        value: shareText,
        onChange: (event) => setShareText(event.target.value),
        onKeyDown: (event) => {
          if (event.key === "Enter") handleShare();
        },
      }),
      h("button", { style: S.button, onClick: handleShare, disabled: shareBusy }, shareBusy ? "解析中…" : "进入直播间"),
    ),
    h(
      "div",
      { style: S.tabs },
      TABS.map((item) =>
        h(
          "button",
          {
            key: item.id,
            style:
              tab === item.id
                ? { ...S.button, background: "var(--color-accent)", color: "#fff" }
                : S.buttonGhost,
            onClick: () => {
              setTab(item.id);
              setRooms([]);
              setOffset(0);
              setHasMore(false);
              setSearchId("");
            },
          },
          item.label,
        ),
      ),
      categories.map((item) => {
        const id = item && item.partition ? String(item.partition.id_str || "") : "";
        if (!id) return null;
        return h(
          "button",
          {
            key: `cat-${id}`,
            style: categoryId === id ? { ...S.button, background: "var(--color-accent)", color: "#fff" } : S.buttonGhost,
            onClick: () => {
              setTab("category");
              setCategoryId(categoryId === id ? "" : id);
            },
          },
          (item.partition && item.partition.title) || id,
        );
      }),
    ),
    tab === "search"
      ? h(
          "div",
          { style: S.head },
          h("input", {
            style: S.input,
            placeholder: "搜索主播 / 直播标题",
            value: keyword,
            onChange: (event) => setKeyword(event.target.value),
            onKeyDown: (event) => {
              if (event.key === "Enter") {
                setSearchId("");
                loadPage("search", 0, "", keyword, "");
              }
            },
          }),
          h(
            "button",
            {
              style: S.button,
              onClick: () => {
                setSearchId("");
                loadPage("search", 0, "", keyword, "");
              },
            },
            "搜索",
          ),
        )
      : null,
    error ? h("div", { style: S.error }, error) : null,
    rooms.length === 0 && !loading && !error
      ? h("div", { style: S.hint }, tab === "follow" ? "关注列表里没有在播的主播" : "暂时没有直播")
      : null,
    h(
      "div",
      { style: S.grid },
      rooms.map((room, index) =>
        h(RoomCard, { key: `${room.web_rid || room.room_id || index}`, room, onOpen: openRoom }),
      ),
    ),
    loading ? h("div", { style: S.hint }, "加载中…") : null,
    hasMore
      ? h(
          "div",
          { style: { display: "flex", justifyContent: "center", marginTop: "16px" } },
          h(
            "button",
            {
              style: S.buttonGhost,
              onClick: () => {
                if (loading) return;
                if (tab === "search") loadPage("search", offset, "", keyword, searchId);
                else if (tab === "category") loadPage("category", offset, categoryId, "", "");
              },
            },
            "加载更多",
          ),
        )
      : null,
    // 弹幕里带出来的福袋信息在列表页也应该可见（主播开福袋时列表页就能看到倒计时）。
    h("div", { style: { marginTop: "18px" } }),
  );
}
export default LiveView;
