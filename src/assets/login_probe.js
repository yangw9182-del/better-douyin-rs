// 抖音登录页内的私信签名参数采集脚本（注入到登录 WebView 的初始化脚本里）。
//
// 背景：私信发送 / 拉历史需要 `dy_relation_signer`（ECDSA 签名参数），它只能由抖音网页里的
// `window.securitySDK.cryptoSDK` 在浏览器上下文里生成，HTTP 请求拿不到。
// payload 必需字段：ticket / ts_sign / public_key / ecdh_key / uid（client_cert、private_key 备用，
// dtrait 是 `x-tt-session-dtrait` 头，可选——拿不到也要先把必需的写进去）。
//
// 设计要点：先写必需字段，dtrait 后台补，绝不因为等 dtrait 而阻塞（上一版就是卡在这里）。
(() => {
    if (window.__dySignerProbeStarted) return;
    window.__dySignerProbeStarted = true;

    const writeCookie = (name, value) => {
        try {
            const encoded = encodeURIComponent(btoa(unescape(encodeURIComponent(JSON.stringify(value)))));
            document.cookie = `${name}=${encoded}; domain=.douyin.com; path=/; max-age=900`;
            document.cookie = `${name}=${encoded}; path=/; max-age=900`;
        } catch (error) {}
    };

    const readCookie = (name) => {
        try {
            const match = document.cookie.match(new RegExp(`(?:^|; )${name}=([^;]+)`));
            if (!match) return null;
            return JSON.parse(decodeURIComponent(escape(atob(decodeURIComponent(match[1])))));
        } catch (error) {
            return null;
        }
    };

    const bytesToBase64 = (value) => {
        try {
            const bytes = Array.from(value instanceof Uint8Array ? value : Object.values(value || {}));
            return btoa(String.fromCharCode(...bytes));
        } catch (error) {
            return "";
        }
    };

    const firstUrl = (value) => {
        if (!value) return "";
        if (typeof value === "string") return value;
        for (const key of ["url_list", "urlList"]) {
            if (Array.isArray(value[key])) {
                const found = value[key].find((item) => typeof item === "string" && item);
                if (found) return found;
            }
        }
        return "";
    };

    const ssrUser = () => {
        try {
            const data = window.SSR_RENDER_DATA;
            return (data && data.app && data.app.odin && data.app.odin.user_info) || {};
        } catch (error) {
            return {};
        }
    };

    const myUid = () => {
        try {
            const data = window.SSR_RENDER_DATA;
            return String(
                (data && data.app && data.app.odin && data.app.odin.user_id) || ssrUser().uid || ""
            );
        } catch (error) {
            return "";
        }
    };

    const privateKey = () => {
        try {
            const stored = localStorage.getItem("security-sdk/s_sdk_crypt_sdk") || "";
            const outer = stored ? JSON.parse(stored) : {};
            const inner = outer && outer.data ? JSON.parse(outer.data) : {};
            return inner && inner.ec_privateKey ? String(inner.ec_privateKey) : "";
        } catch (error) {
            return "";
        }
    };

    // 从 localStorage / window 里捞 `x-tt-session-dtrait`（抖音把它缓存在本地）。
    const readStoredDtrait = () => {
        const direct = [window.__dtrait__, window.__dyRelationLatestDtrait];
        for (const value of direct) {
            if (String(value || "").trim().length > 20) return String(value).trim();
        }
        for (const storage of [window.localStorage, window.sessionStorage]) {
            try {
                for (let index = 0; index < storage.length; index += 1) {
                    const key = storage.key(index);
                    if (/dtrait/i.test(String(key || ""))) {
                        const value = storage.getItem(key);
                        if (String(value || "").trim().length > 20) return String(value).trim();
                    }
                }
            } catch (error) {}
        }
        return "";
    };

    // 抓 dtrait：抖音把 `x-tt-session-dtrait` 塞在请求头里，patch 掉 XHR / fetch 就能拿到。
    const patchDtrait = () => {
        if (window.__dyDtraitPatched) return;
        window.__dyDtraitPatched = true;
        const emit = (value) => {
            const text = String(value || "").trim();
            if (text.length > 20) window.__dyRelationLatestDtrait = text;
        };
        try {
            const original = XMLHttpRequest.prototype.setRequestHeader;
            XMLHttpRequest.prototype.setRequestHeader = function (key, value) {
                if (String(key).toLowerCase() === "x-tt-session-dtrait") emit(value);
                return original.apply(this, arguments);
            };
        } catch (error) {}
        try {
            const originalFetch = window.fetch;
            window.fetch = function (input, init) {
                try {
                    const headers = (init && init.headers) || (input && input.headers);
                    let value = "";
                    if (headers && typeof headers.get === "function") value = headers.get("x-tt-session-dtrait") || "";
                    else if (Array.isArray(headers)) {
                        const found = headers.find((item) => String(item && item[0]).toLowerCase() === "x-tt-session-dtrait");
                        value = (found && found[1]) || "";
                    } else if (headers && typeof headers === "object") {
                        value = headers["x-tt-session-dtrait"] || "";
                    }
                    if (value) emit(value);
                } catch (error) {}
                return originalFetch.apply(this, arguments);
            };
        } catch (error) {}
    };

    const writeProfile = () => {
        const user = ssrUser();
        if (!user || (!user.uid && !user.sec_uid)) return;
        writeCookie("dy_current_user_profile", {
            uid: String(user.uid || myUid() || ""),
            sec_uid: String(user.sec_uid || ""),
            nickname: String(user.nickname || ""),
            unique_id: String(user.unique_id || ""),
            short_id: String(user.short_id || ""),
            avatar_thumb: firstUrl(user.avatar_thumb),
            avatar_medium: firstUrl(user.avatar_medium || user.avatar_larger),
        });
    };

    // ★ 2026-11-19 v2：持续同步 signer 到与 Cookie 同批。
    // 旧版 collect() 只在页面加载时尝试 40 次（约 1 分钟）就整体放弃；用户扫码通常
    // 在开窗几分钟之后，此时 probe 已死 → dy_relation_signer 永远不会写 → 写请求
    // （点赞/收藏/关注）没有 bd-ticket-guard-* 头 → 被判「需要滑块验证」→ 会话被踢。
    // 现在改成无硬上限的循环：每 1.5s 重新调 cryptoSDK.getKeysInfoWithOrigin 取
    // 当前会话的票（登录前后 cryptoSDK 会给不同的 ticket），票一变就把新 signer
    // 写进 dy_relation_signer。login_api status_sync 会等到 signer 与 Cookie 同批
    // 才接受关窗，从此不再出现「登录成功但签名是旧批/缺失」。
    const syncLoop = async (round) => {
        const crypto = window.securitySDK && window.securitySDK.cryptoSDK;
        if (!crypto) {
            // SDK 还没就绪（精选页可能不带）——继续等，最长约 40 分钟。
            if (round < 2400) setTimeout(() => syncLoop(round + 1), 1000);
            return;
        }
        let info = null;
        try {
            info = await crypto.getKeysInfoWithOrigin({ certType: "header", scene: "web_protect" });
        } catch (error) {}
        const sign = (info && info.sign) || {};
        if (sign.ticket && sign.ts_sign) {
            let ecdhKey = "";
            try {
                ecdhKey = bytesToBase64(await crypto.initECDHKey());
            } catch (error) {}
            const clientCert = String(sign.client_cert || "");
            const payload = {
                ticket: String(sign.ticket || ""),
                ts_sign: String(sign.ts_sign || ""),
                public_key: String((info && info.b64PubKey) || clientCert.replace(/^pub\./, "") || ""),
                client_cert: clientCert,
                private_key: privateKey() || "",
                ecdh_key: ecdhKey,
                uid: myUid(),
                dtrait: window.__dyRelationLatestDtrait || readStoredDtrait() || "",
            };
            // 必需字段齐了才写；票没变就不重写（避免 cookie 抖动）。
            if (
                payload.ticket &&
                payload.ts_sign &&
                payload.public_key &&
                payload.ecdh_key &&
                payload.uid &&
                payload.ticket !== lastWrittenTicket
            ) {
                writeCookie("dy_relation_signer", payload);
                lastWrittenTicket = payload.ticket;
                writeProfile();
            }
        }
        patchDtrait();
        if (window.__dyRelationLatestDtrait) {
            const existing = readCookie("dy_relation_signer");
            if (existing && existing.dtrait !== window.__dyRelationLatestDtrait) {
                writeCookie("dy_relation_signer", { ...existing, dtrait: window.__dyRelationLatestDtrait });
            }
        }
        setTimeout(() => syncLoop(round + 1), 1500);
    };

    let lastWrittenTicket = "";
    writeProfile();
    setTimeout(writeProfile, 1200);
    setTimeout(writeProfile, 3000);
    // 启动同步循环（把上面 collect 的全套逻辑替换掉）。
    syncLoop(0);
})();
