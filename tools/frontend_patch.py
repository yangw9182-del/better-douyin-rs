# -*- coding: utf-8 -*-
"""把 web/assets 里那 34 KB 手工补丁变成可复现的一步。

## 为什么需要这个

`web/assets` 不是前端源码的干净产物。上游 `better-douyin-py/frontend` 用
`vite build` 编出来的东西我们逐字节比对过（归一化 CRLF 后 17/17 完全一致），
但 `web/assets` 里有 5 个文件被**手工改过 minified 产物**，共 +34,407 字节，
前端源码树里找不到对应代码：

| 文件 | 补丁 |
|---|---|
| fullscreen-player-BplDyva9.js | +16,807 B |
| index-B4PgFG0T.js | +6,665 B |
| style-1Xp1QAWt.css | +5,099 B |
| settings-view-CUJcVxKM.js | +4,582 B |
| friends-status-view-zKCU_Lgs.js | +1,254 B |

另有 4 份文件**不在上游构建里**，重建后会整个消失（不会报错，只 404），
由 `EXTRA_FILES` 在 apply 阶段一并复制：

| 文件 | 来源 |
|---|---|
| live-view-BdLiveV1.js | 手写的直播视图 ES 模块（含直播发弹幕 / 礼物面板） |
| discover-view-BdDiscV1.js | 手写的发现视图 ES 模块（热搜/搜索/精选/社交流/达人/B 站） |
| hls.light.min.js | hls.js 1.7.5 light 版（Apache-2.0），播放 HLS 用 |
| hls.LICENSE.txt | 上面那份的许可证原文 |

这些补丁撑着 13 项功能（播放器内联弹幕、作品/合集/播放历史三 tab、合集逐集进度、
`history/read` 官方已看对账、私信重试、带货过滤、毛玻璃 CSS、直播视图、发现视图、
相关推荐真接口、官方表情目录、设置页「运行状态」卡、私信已读回传），外加 live-view
里新接的「发直播评论」和「送礼」（后端 `/api/live_comment` / `/api/live_gifts` /
`/api/live_gift_send`）。
**只要前端重建一次，它们全部静默消失，而且没有任何报错。**

## 这个脚本干什么

1. `capture`：从「上游 pristine」+「现有 web/assets」生成 `tools/frontend-patches/*.hunks.json`
   （每段带 `at`/`drop`/`ins`，重建后与 patched 逐字节相等才算通过）。
2. `apply`：对一份新构建的 dist 施加全部 hunk，写出 patched 结果并校验 sha256。

分段的切法固定为「在 `;` `{` `}` 之后切开」，因为 minified JS/CSS 的语句边界就在
这三个字符上；这比按字符做 diff 快三个数量级，而且位置稳定。

## 用法

    # 施加到新构建（默认产物目录 ../better-douyin-py/src/web/react_dist）
    py -I tools/frontend_patch.py apply --dist <新构建目录>

    # 重新采集（现 web/assets 是权威来源）
    py -I tools/frontend_patch.py capture

## 补丁改完必须真机跑一遍

`capture`/`apply` 只保证字节相等，`esbuild --bundle` 只保证语法合法 ——
2026-12-14 两次运行时崩溃（`bduEmoState is not defined`、`e.jsx is not
a function`）都是「两项校验全过、真机一开就白屏」。所以最后一关是

    py -I tools/cdp_eval.py --reload

它走 `Network.setCacheDisabled` + `Page.reload(ignoreCache)`（WebView2 对
`/assets/*.js` 有强缓存，普通 reload 会拿旧文件），然后把 `innerText`
打出来；看到「应用加载出错」就是补丁有问题。

## 这还不是终点

真正的修法是把这 13 项功能回植到 `frontend/src/**/*.tsx`，让它由 `vite build` 原生编出来。
在那之前，这个脚本保证「重建 + apply」得到的产物与现在线上跑的逐字节相同。
"""
import argparse
import hashlib
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
PATCH_DIR = os.path.join(HERE, "frontend-patches")
SHIPPED = os.path.join(ROOT, "web", "assets")
# 上游前端源码的构建产物（`vite build` 的 outDir），只用于 capture 时取「改前」基准
UPSTREAM = os.path.join(os.path.dirname(ROOT), "better-douyin-py", "src", "web", "react_dist", "assets")

# minified 语句边界：`;` `{` `}` 之后切开。三者的位置在两类产物里都稳定。
SEP = re.compile(r"(?<=[;{}])")


def normalize(path):
    """统一成 LF 读取：仓库里 `web/assets` 是 CRLF，vite 产物是 LF，逐字节比会全盘误报。"""
    with open(path, encoding="utf-8", newline="") as handle:
        return handle.read().replace("\r\n", "\n")


def sha256(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def load_index():
    with open(os.path.join(PATCH_DIR, "index.json"), encoding="utf-8") as handle:
        return json.load(handle)


# 上游 `vite build` 里根本没有、只存在于本仓库 web/assets 的文件。
#
# 它们不是「minified 产物上的补丁」，而是**整份手写/第三方的资源**，重建后
# 会整个消失（不会有报错，只会 404）。所以 apply 阶段必须把它们一起复制过去：
#   · live-view-BdLiveV1.js —— 直播视图，手写的 ES 模块（不参与构建，见其文件头）；
    #   · discover-view-BdDiscV1.js —— 发现视图（热搜/搜索/精选/社交流/达人/B 站），同样手写；
#   · hls.light.min.js     —— hls.js 1.7.5 的 light UMD 版（Apache-2.0），
#                             Chromium 桌面版没有原生 HLS，直播间靠它播放；
#   · hls.LICENSE.txt      —— 上面那份的许可证原文，分发必须带上。
EXTRA_FILES = [
    "live-view-BdLiveV1.js",
    "discover-view-BdDiscV1.js",
    "hls.light.min.js",
    "hls.LICENSE.txt",
]


def cmd_extra(dist_dir):
    """把 EXTRA_FILES 复制进新构建目录（覆盖同名文件）。

    只在这三个文件确实存在于 `web/assets` 时复制 —— 它们才是权威来源，
    和 hunk 补丁一样「以现 web/assets 为准」。
    """
    missing = 0
    for name in EXTRA_FILES:
        src = os.path.join(SHIPPED, name)
        if not os.path.isfile(src):
            print("MISS  %s（web/assets 里没有这份文件）" % name)
            missing += 1
            continue
        dst = os.path.join(dist_dir, name)
        os.makedirs(os.path.dirname(dst) or ".", exist_ok=True)
        with open(src, "rb") as reader, open(dst, "wb") as writer:
            writer.write(reader.read())
        print("COPY  %-38s %8dB" % (name, os.path.getsize(src)))
    return 1 if missing else 0


def apply_one(upstream_text, hunks):
    """按 hunk 位置把补丁贴上去。

    hunk 记的是「在上游分段数组里的下标 `at`，删掉 `drop` 段，插入 `ins` 段」。
    上游文件必须是采集时那一份，否则下标会错位 —— 所以入口先校验 sha256。
    """
    segments = SEP.split(upstream_text)
    out = []
    cursor = 0
    for hunk in hunks:
        at = hunk["at"]
        out.extend(segments[cursor:at])
        out.extend(hunk["ins"])
        cursor = at + hunk["drop"]
    out.extend(segments[cursor:])
    return "".join(out)


def cmd_apply(dist_dir):
    index = load_index()
    failed = 0
    for name, meta in sorted(index.items()):
        src = os.path.join(dist_dir, name)
        if not os.path.exists(src):
            # dist 里的文件名带内容 hash；源码没变时 hash 不会变，变了说明上游动过。
            print("MISS  %s（新构建里没有这个文件）" % name)
            failed += 1
            continue
        text = normalize(src)
        got = sha256(text)
        if got != meta["upstream_sha256"]:
            print("DRIFT %s\n      新构建 %s\n      采集时 %s\n"
                  "      → 上游这份文件变了，hunk 下标已失效，必须重新 capture。"
                  % (name, got[:16], meta["upstream_sha256"][:16]))
            failed += 1
            continue
        with open(os.path.join(PATCH_DIR, name + ".hunks.json"), encoding="utf-8") as handle:
            hunks = json.load(handle)
        patched = apply_one(text, hunks)
        out_sha = sha256(patched)
        if out_sha != meta["patched_sha256"]:
            print("BAD   %s 贴完的 sha256 与线上不一致（%s != %s）"
                  % (name, out_sha[:16], meta["patched_sha256"][:16]))
            failed += 1
            continue
        # 写回时保持 CRLF：Windows 上备注类工具与部署脚本都按文本处理
        with open(src, "w", encoding="utf-8", newline="\r\n") as handle:
            handle.write(patched)
        print("OK    %-38s hunks=%3d  +%dB" % (name, len(hunks), len(patched.encode()) - len(text.encode())))
    if failed:
        print("\n%d 个文件没贴上 —— 前端不要部署。" % failed)
        return 1
    print("\n全部 %d 个文件已贴上并逐字节校验通过。" % len(index))
    extra_failed = cmd_extra(dist_dir)
    if extra_failed:
        print("\n手写/第三方资源没复制全 —— 前端不要部署。")
        return 1
    return 0


def cmd_capture():
    """从「上游 pristine」+「现 web/assets」重新生成 hunk 数据。"""
    import difflib
    os.makedirs(PATCH_DIR, exist_ok=True)
    index = {}
    for name in sorted(os.listdir(SHIPPED)):
        if ".bak" in name:
            continue
        src = os.path.join(SHIPPED, name)
        ref = os.path.join(UPSTREAM, name)
        if not os.path.isfile(ref):
            continue
        a = normalize(ref)
        b = normalize(src)
        if a == b:
            continue
        seg_a = SEP.split(a)
        seg_b = SEP.split(b)
        sm = difflib.SequenceMatcher(None, seg_a, seg_b, autojunk=False)
        hunks = []
        rebuilt = []
        for tag, i1, i2, j1, j2 in sm.get_opcodes():
            if tag == "equal":
                rebuilt.extend(seg_a[i1:i2])
                continue
            rebuilt.extend(seg_b[j1:j2])
            hunks.append({"at": i1, "drop": i2 - i1, "ins": seg_b[j1:j2]})
        if "".join(rebuilt) != b:
            print("FAIL  %s 重建结果与现产物不等，拒绝写入" % name)
            return 1
        with open(os.path.join(PATCH_DIR, name + ".hunks.json"), "w", encoding="utf-8") as handle:
            json.dump(hunks, handle, ensure_ascii=False, indent=1)
        index[name] = {
            "upstream_sha256": sha256(a),
            "patched_sha256": sha256(b),
            "segments": len(seg_a),
            "hunks": len(hunks),
            "added_bytes": len(b.encode()) - len(a.encode()),
        }
        print("CAPTURE %-38s hunks=%3d  +%dB" % (name, len(hunks), index[name]["added_bytes"]))
    with open(os.path.join(PATCH_DIR, "index.json"), "w", encoding="utf-8") as handle:
        json.dump(index, handle, ensure_ascii=False, indent=1)
    print("\n%d 个文件已采集到 %s" % (len(index), PATCH_DIR))
    return 0


def main():
    parser = argparse.ArgumentParser(description="web/assets 手工补丁的采集与应用")
    sub = parser.add_subparsers(dest="cmd", required=True)
    p_apply = sub.add_parser("apply", help="把补丁贴到一份新构建上")
    p_apply.add_argument("--dist", default=UPSTREAM, help="新构建产物目录（默认上游 react_dist/assets）")
    sub.add_parser("capture", help="从现 web/assets 重新采集补丁")
    args = parser.parse_args()
    if args.cmd == "apply":
        return cmd_apply(args.dist)
    return cmd_capture()

if __name__ == "__main__":
    sys.exit(main())
