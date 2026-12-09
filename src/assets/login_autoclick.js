// 登录窗口的「自动打开登录弹层」脚本（注入到登录 WebView 的初始化脚本里）。
//
// 背景：窗口打开 https://www.douyin.com/ 会被重定向到 /jingxuan（精选页），页面上
// 只有一个右上角的「登录」小按钮，不会自动弹登录框。用户看到的是信息流，
// 根本不知道要点哪里 —— 这是「账号登录不了」的最后一段链路。
//
// ★ 2026-11-15 修复「点登录状态就丢失」：
//   旧实现的 `popupOpened()` 只检查 `document.body.innerText.slice(0, 4000)`，
//   而抖音精选页的 body 文本有 4400+ 字符，「扫码登录/验证码登录」这些字样出现在
//   索引 4300 之后，**被 slice 切掉了** → 判定恒为「弹层没打开」→ 每 1.5 秒再点一次
//   右上角「登录」按钮 → 弹层被 toggle 关掉 → 用户输到一半的手机号/验证码全部丢失。
//   这就是用户报的「点登录，状态就丢失」。
//
//   现在改成：
//   1. `popupOpened()` 用**结构化判据**（手机号/验证码输入框、二维码画布、dialog 角色），
//      不再依赖对 body 文本截断做正则；文本兜底也不再截断。
//   2. 弹层**打开过一次就永久停止点击**（`openedOnce`）—— 绝不再碰「登录」按钮，
//      避免把用户正在填的表单切走。
//   3. 用户手动关掉弹层后最多允许重开 1 次，之后彻底放手，不再骚扰。
//   4. `loggedIn()` 只作为辅助早退条件（sessionid 是 HttpOnly，document.cookie 读不到，
//      所以它基本恒 false；真正的登录判定在主进程用 CookieManager 读全量 Cookie）。
(() => {
    if (window.__dyLoginAutoOpenStarted) return;
    window.__dyLoginAutoOpenStarted = true;

    // ★ 2026-12-09：主进程确认登录态被接受后会注入 `window.__dyLoginDone = true`。
    //   必须优先信这个标记 —— `sessionid` 是 HttpOnly，`document.cookie` 永远读不到，
    //   只靠正则判定的话登录成功后仍被当成「未登录」→ tick 把页面剥掉、重开登录弹层、
    //   反复导航（用户报的「登录页一直刷新」）。标记一旦置位就彻底停手。
    const loggedIn = () =>
        window.__dyLoginDone === true || /(?:^|;\s*)sessionid=/.test(document.cookie || "");

    const visible = (el) => {
        if (!el || !el.getBoundingClientRect) return false;
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0 && r.bottom > 0 && r.top < window.innerHeight + 400;
    };

    // 找「登录」入口：优先 data-e2e，其次文本正好是「登录」的最小可见元素。
    //
    // ★ 2026-12-07 实测补充：抖音新版 `/jingxuan` 精选页的顶栏**已经没有「登录」按钮**
    //   （只有 精选/推荐/AI抖音/关注/朋友/我的/直播/放映厅/短剧/小游戏 + 搜索/客户端），
    //   `[data-e2e="login-button"]`、`a[href*="login"]`、文本恰为「登录」全部返回 null。
    //   旧实现在这种情况下 `tryOpen()` 永远返回 false → 弹层永远打不开 → 用户对着一屏
    //   信息流发呆。现在的兜底顺序：
    //     a) 上面两条老判据（登录按钮还在的机型/版本）
    //     b) 「我的」入口 —— 未登录时点它抖音会直接弹登录面板
    //     c) 页面里任何触发登录的元素：`[class*="login"]`、文本含「登录」但很短
    const clickableAt = (el) => {
        try {
            el.click();
        } catch (error) {}
        try {
            ["mousedown", "mouseup", "pointerdown", "pointerup"].forEach((type) => {
                el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, view: window }));
            });
        } catch (error) {}
    };

    const findLoginTriggers = () => {
        const out = [];
        // b) 「我的」
        const mine = document.querySelector(
            '[data-e2e="nav-profile"], [data-e2e="user-tab"], a[href*="/user/"], a[href*="/profile"]'
        );
        if (mine && visible(mine)) out.push(mine);
        // c) 扫描短文本「登录」/「我的」（不要求恰好等于）
        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
        let node = walker.currentNode;
        let guard = 0;
        while (node && guard < 4000) {
            guard += 1;
            const raw = (node.innerText || "").trim();
            if (raw.length > 0 && raw.length <= 6 && visible(node) && node.children.length <= 2) {
                if (raw === "我的" || raw.indexOf("登录") >= 0) {
                    out.push(node);
                    if (out.length >= 6) break;
                }
            }
            node = walker.nextNode();
        }
        return out;
    };

    const findLoginEntry = () => {
        const byE2E = document.querySelector(
            '[data-e2e="login-button"], [data-e2e="login"], [data-e2e="nav-login"], a[href*="login"]'
        );
        if (byE2E && visible(byE2E)) return byE2E;

        let best = null;
        let bestArea = Infinity;
        const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
        let node = walker.currentNode;
        while (node) {
            const text = (node.innerText || "").trim();
            if (text === "登录" && visible(node)) {
                const r = node.getBoundingClientRect();
                const area = r.width * r.height;
                if (area < bestArea) {
                    bestArea = area;
                    best = node;
                }
            }
            node = walker.nextNode();
        }
        return best;
    };

    // 弹层是否已经出现。用结构化判据，不截断文本。
    const popupOpened = () => {
        if (document.querySelector('[role="dialog"]')) return true;
        // 手机号 / 验证码输入框：只要出现任意一个，就是登录表单已经渲染。
        if (document.querySelector('input[placeholder*="手机号"]')) return true;
        if (document.querySelector('input[placeholder*="验证码"]')) return true;
        // 二维码画布 / 登录扫码区域。
        if (document.querySelector('canvas') && document.querySelector('input[placeholder*="手机号"]')) return true;
        // 文本兜底：全文，不 slice。
        const text = document.body ? document.body.innerText || "" : "";
        return /扫码登录|二维码|手机号登录|验证码登录|密码登录|请使用抖音/.test(text);
    };

    // ★ 2026-11-18 修复「扫码了还是显示未登录」：
    //   抖音现在的扫码流程是**两步**——扫码只是把账号授权给这台设备，随后弹层里会
    //   出现一个确认横幅「<昵称> 一键登录」。**不点这个按钮，服务端不会签发 session**：
    //   实测扫完码后 `sid_guard` 的 TTL 只有 21600 秒（6 小时，临时态）、`is_dbsc=false`、
    //   页内 `user/profile/self` 恒 `status_code:8`；点了「一键登录」之后立刻变成
    //   TTL 5183999（60 天）、`is_dbsc=true`、`self` 返回 `code 0 + 昵称`。
    //   用户眼里这就是「我明明登录了，它说失效」——其实是卡在最后一步没点。
    const oneKeyLoginEntry = () => {
        const els = Array.prototype.slice.call(
            document.querySelectorAll('button,a,div,span,[role="button"]')
        );
        for (let i = els.length - 1; i >= 0; i -= 1) {
            const el = els[i];
            const text = (el.innerText || el.textContent || "").trim();
            if (text.length > 14) continue;
            if (text.indexOf("一键登录") < 0) continue;
            if (!visible(el)) continue;
            const r = el.getBoundingClientRect();
            if (r.width < 40) continue;
            return el;
        }
        return null;
    };

    // 返回 true 表示「点到了确认按钮」（不管服务端最终认不认，至少把流程走完）。
    const confirmOneKeyLogin = () => {
        const el = oneKeyLoginEntry();
        if (!el) return false;
        // ★ 2026-11-19：通知 login_probe.js「一键登录」已被点掉，让它重新采集
        // 登录后的 signer（dy_relation_signer 里的 ticket 必须与 Cookie 同批，
        // 否则点赞/收藏等写请求被判「票不对」→ 先滑块再踢会话）。
        window.__dyOneKeyConfirmed = true;
        try {
            el.click();
        } catch (error) {}
        try {
            ["mousedown", "mouseup", "pointerdown", "pointerup"].forEach((type) => {
                el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, view: window }));
            });
        } catch (error) {}
        return true;
    };

    let confirmClicks = 0;    // 「一键登录」最多点 3 次，避免误触导致反复弹

    let openedOnce = false;   // 弹层成功打开过 —— 之后永不自动点击
    let reopenBudget = 1;     // 用户手动关闭后最多再开 1 次

    // ── ★ 2026-11-22 等待扫码态极致降 CPU ─────────────────────────────
    // 实测（CPU 攻坚第二轮）：登录窗开在 /jingxuan 精选页等扫码时，页面 feed 的
    // 动画/合成/预加载把 renderer 烧到 89% 核心，但用户这一步只需要看二维码。
    // 把「二维码所在的最外层 fixed 容器（登录弹层）」之外的 body 子元素全
    // display:none 后，renderer 直接降到 7.8% —— 等待扫码全程基本零消耗。
    // 安全边界：
    //   - 被隐藏的只有 body 的直接子元素（弹层容器、及其内部的一键登录横幅不碰）；
    //   - 主进程拿 Cookie（CookieManager）与 signer（页面 JS）都不依赖 DOM 可见，
    //     autoclick 找「一键登录」横幅也在弹层容器内 → 功能零影响；
    //   - 用户手动关掉弹层要重开（reopenBudget）时 restoreStrip 恢复原样。
    let stripDone = false;
    let stripKeep = null;       // 被保留的弹层容器引用
    let stripHidden = [];       // 被隐藏的 body 直接子元素（用于恢复）

    const loginDialogRoot = () => {
        // 首选：≥100px 的 data:image 二维码图的最外层 fixed 祖先
        const imgs = document.querySelectorAll('img[src^="data:image"]');
        for (let i = 0; i < imgs.length; i += 1) {
            const r = imgs[i].getBoundingClientRect();
            if (r.width >= 100 && r.height >= 100) {
                let el = imgs[i];
                let keep = el;
                while (el && el !== document.body) {
                    if (getComputedStyle(el).position === 'fixed') keep = el;
                    el = el.parentElement;
                }
                return keep;
            }
        }
        // 兜底：手机号/验证码输入框的 fixed 祖先
        const phone = document.querySelector('input[placeholder*="手机号"], input[placeholder*="验证码"]');
        if (phone) {
            let el = phone;
            let keep = phone;
            while (el && el !== document.body) {
                if (getComputedStyle(el).position === 'fixed') keep = el;
                el = el.parentElement;
            }
            return keep;
        }
        return null;
    };

    const restoreStrip = () => {
        for (const el of stripHidden) {
            try { if (el && el.style) el.style.removeProperty('display'); } catch (error) {}
        }
        stripHidden = [];
        stripDone = false;
        stripKeep = null;
    };

    // ★ 2026-12-07 修复「登录窗口全白，什么都没有」（用户实测报障）：
    //   旧的恢复条件只判 `!stripKeep.isConnected` —— 但弹层被关掉时 React 往往只是
    //   把它 `display:none` / 移出渲染，DOM 引用**仍然 isConnected**，于是
    //   `stripDone` 永远为真、那 165 个被隐藏的 body 直接子元素**永久不可见**。
    //   此时整个页面只剩一个不可见的弹层 => 纯白窗口，用户完全无从下手。
    //   实测复现：人工把弹层容器 display:none 后，stripCount 恒 165、
    //   body.innerText 从 80 字掉到 0 字、visibleKids 恒 4 但可见面积仅 1296px²，
    //   而且等了 7 秒也不恢复。
    //   现在改为按「弹层是否仍然可见」判断，不可见就立刻恢复整页。
    const stripKeepVisible = () => {
        if (!stripKeep || !stripKeep.isConnected) return false;
        const r = stripKeep.getBoundingClientRect();
        if (r.width < 2 || r.height < 2) return false;
        const cs = getComputedStyle(stripKeep);
        if (cs.display === 'none' || cs.visibility === 'hidden' || cs.opacity === '0') return false;
        return true;
    };

    const ensureStrip = () => {
        // 已 strip：只做轻量维护 —— 弹层容器被 React 卸载（!isConnected）或
        // 被隐藏（display:none / 尺寸归零）说明它已经不在界面上，必须恢复整页，
        // 否则用户看到的就是一屏纯白。
        if (stripDone) {
            if (!stripKeepVisible()) restoreStrip();
            return;
        }
        const keep = loginDialogRoot();
        if (!keep) return;
        const kids = Array.prototype.slice.call(document.body.children);
        let hidden = 0;
        for (let i = 0; i < kids.length; i += 1) {
            const k = kids[i];
            if (k === keep || k.contains(keep)) continue;
            try {
                k.style.setProperty('display', 'none', 'important');
                stripHidden.push(k);
                hidden += 1;
            } catch (error) {}
        }
        if (hidden > 0) {
            stripDone = true;
            stripKeep = keep;
        }
    };

    const tryOpen = () => {
        if (loggedIn()) return true;
        if (popupOpened()) {
            openedOnce = true;
            return true;
        }
        if (openedOnce || reopenBudget <= 0) return true; // 已经开过，不再动

        // 第一优先：老的「登录」按钮判据（部分机型/版本还有）。
        const entry = findLoginEntry();
        if (entry) {
            clickableAt(entry);
            if (popupOpened()) {
                openedOnce = true;
                return true;
            }
            return false;
        }

        // ★ 2026-12-07：新版精选页顶栏没有「登录」按钮，`findLoginEntry()` 恒 null。
        //   兜底依次点「我的」等入口 —— 未登录时点它们抖音会直接弹登录面板。
        const triggers = findLoginTriggers();
        for (let i = 0; i < triggers.length; i += 1) {
            clickableAt(triggers[i]);
            // 弹层是异步渲染的，给它一点时间（本函数每 1.5s 才被调一次，
            // 这里不能再 sleep，改为点完就返回，靠下一轮 tick 复判）。
            if (popupOpened()) {
                openedOnce = true;
                restoreStrip();
                return true;
            }
        }
        return false;
    };

    let attempts = 0;
    const tick = () => {
        attempts += 1;
        // ★ 2026-11-19 修复「扫码后确认横幅没人点」：
        //   原来的 `attempts > 40`（约 60 秒）就整体放弃 —— 但从窗口出现到用户
        //   掏出手机扫码、确认，往往超过一分钟；脚本一放弃，随后出现的
        //   「<昵称> 一键登录」横幅就永远没人点了 → 只有 6 小时临时态会话
        //   （sid_guard TTL 21600、is_dbsc=false），登录后一分钟就失效。
        //   现在上限放宽到约 60 分钟（2400 tick × 1.5s），期间确认横幅一出现就会点掉。
        //   ★ 2026-11-20 再放宽到 28800 tick ≈ 12 小时：登录窗 --timeout 最长开 2 小时
        //   （7200s），用户可能在第 70 分钟才回来扫码，2400 的上限会把确认横幅的
        //   轮询提前掐死 → 又只剩 6h 临时态。反正每轮 tick 只做一次 DOM 查询，
        //   循环活着除了每 1.5s 几毫秒的查询没有任何代价。
        if (attempts > 28800) return;

        // ★ 2026-12-09：主进程已确认登录（__dyLoginDone / sessionid 可见）→ 立刻收手：
        //   把被 strip 掉的页面恢复回原样（否则关掉弹层后整窗纯白），然后不再排下一轮。
        //   这一条必须放在最前面，否则下面 `openedOnce` 分支会把已登录的页面当成
        //   「弹层被用户关了」→ restoreStrip + 重置 openedOnce → 又去点登录入口，
        //   就是用户看到的「登录页一直刷新」。
        if (loggedIn()) {
            restoreStrip();
            return;
        }

        // ★ 2026-11-20 修复「确认横幅从未被点」的真正根因（比超时更根本）：
        //   旧实现里 `tryOpen()` 点开弹层后置 `openedOnce=true` 并返回 true，
        //   tick 走到 `if (openedOnce){...return;}` / `if (tryOpen()){return;}`
        //   就**不再 setTimeout 排下一次**——tick 链在弹层打开那一刻永久死亡。
        //   之后用户扫码出现「一键登录」横幅时，confirmOneKeyLogin() 永远不会被调用
        //   → 服务端只签发 6 小时临时态（TTL 21600 / is_dbsc=false）→ 登录即失效。
        //   正确做法：**tick 循环永不停止**，每 1.5s 无条件排下一次，只用分支状态
        //   决定当轮动作（确认横幅 > 重开机会 > 首次打开），不靠 return 分支停链。
        if (confirmClicks < 3 && confirmOneKeyLogin()) {
            confirmClicks += 1;
        } else if (openedOnce) {
            // 弹层已开过：它一旦消失（用户手动关了 / React 卸载了）就必须做两件事，
            // 且**两件事都必须无条件执行**：
            //   1) 立刻 restoreStrip() —— 否则那 165 个被 display:none 的 body
            //      直接子元素永久不可见，整窗纯白（2026-12-07 用户实测报障）；
            //   2) reopenBudget 还有余额就重开一次弹层。
            // ★ 旧实现在 (1) 上也带了 `reopenBudget > 0` 的条件，而 reopenBudget
            //   只有 1 —— 一旦弹层第二次消失（余额已耗尽），恢复逻辑再也不执行，
            //   用户就是对着纯白窗口。现在把「恢复页面」和「重开弹层」彻底解耦。
            if (!popupOpened() && !loggedIn()) {
                restoreStrip();
                if (reopenBudget > 0) {
                    reopenBudget -= 1;
                    openedOnce = false;
                    attempts = Math.max(0, attempts - 20); // 给回一点重试次数
                }
            }
        } else {
            tryOpen();
        }
        ensureStrip();
        setTimeout(tick, 1500);
    };

    const onReady = () => setTimeout(tick, 1200);
    if (document.readyState === "complete" || document.readyState === "interactive") {
        onReady();
    } else {
        document.addEventListener("DOMContentLoaded", onReady, { once: true });
    }
})();