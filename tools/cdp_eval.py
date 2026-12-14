# -*- coding: utf-8 -*-
"""在跑起来的桌面版里执行一段 JS，用来验证前端补丁的**运行时**行为。

## 为什么需要这个

`frontend_patch.py` 能保证「新构建 + apply」与 `web/assets` 逐字节相同，
`esbuild --bundle` 能保证产物**语法**过得去 —— 但两者都看不出运行时错误。
2026-12-14 真机跑的时候就吃了两次：

1. 模块级声明还是旧名 `bduEmoMap`，引用处却写成 `bduEmoState` →
   `ReferenceError` → 整棵 React 树崩成「应用加载出错」；
2. 运行状态卡里 `row(e,t)` 的形参 `e` 遮住了模块级 jsx 工厂 `e` →
   `TypeError: e.jsx is not a function`，同样整页崩。

两次都是 esbuild 通过、字节校验通过、真机一开就白屏。所以补丁上线的
最后一步必须是「在真窗口里跑一遍」。

## 用法

前置：桌面版带 CDP 端口起来（`BD_CDP_PORT=9223`），主进程日志里能看到
`DevTools listening`。

    py -I tools/cdp_eval.py "document.body.innerText.slice(0,200)"

    # 硬刷新（绕过 WebView2 磁盘缓存，补丁改完必须走这条）
    py -I tools/cdp_eval.py --reload

    # 端到端点一个按钮
    py -I tools/cdp_eval.py "(()=>{const b=Array.from(document.querySelectorAll('button')).find(x=>x.textContent.trim()==='设置');b.click();return 'ok'})()"

## 一个坑

WebView2 对 `/assets/*.js` 有强缓存，普通 `location.reload()` 仍可能拿旧
文件。`--reload` 走的是 `Network.setCacheDisabled` + `Page.reload(ignoreCache)`，
补丁验证必须用它，否则会以为补丁没生效。
"""
import argparse
import json
import sys
import time
import urllib.request

import websocket


def page_target(port):
    pages = json.load(urllib.request.urlopen("http://127.0.0.1:%d/json/list" % port))
    for page in pages:
        if page.get("type") == "page":
            return page["webSocketDebuggerUrl"]
    raise SystemExit("没有找到 page target（应用可能还没起窗口）")


def main():
    parser = argparse.ArgumentParser(description="在桌面版页面上下文里执行 JS")
    parser.add_argument("expr", nargs="?", help="要执行的表达式（支持 await）")
    parser.add_argument("--port", type=int, default=9223)
    parser.add_argument("--reload", action="store_true", help="先硬刷新再读 innerText")
    parser.add_argument("--timeout", type=float, default=40.0)
    args = parser.parse_args()
    if not args.expr and not args.reload:
        parser.error("要么给表达式，要么加 --reload")

    ws = websocket.create_connection(page_target(args.port), timeout=args.timeout)
    if args.reload:
        # 关缓存再刷，否则 WebView2 会给回旧 assets。
        for mid, method, params in [
            (1, "Network.enable", {}),
            (2, "Network.setCacheDisabled", {"cacheDisabled": True}),
            (3, "Page.enable", {}),
        ]:
            ws.send(json.dumps({"id": mid, "method": method, "params": params}))
        time.sleep(0.4)
        ws.send(json.dumps({"id": 4, "method": "Page.reload", "params": {"ignoreCache": True}}))
        time.sleep(6.0)
        args.expr = args.expr or "document.body.innerText.slice(0,600)"

    ws.send(
        json.dumps(
            {
                "id": 9,
                "method": "Runtime.evaluate",
                # awaitPromise + returnByValue：页面里的 async 表达式能直接拿到值
                "params": {"expression": args.expr, "returnByValue": True, "awaitPromise": True},
            }
        )
    )
    while True:
        msg = json.loads(ws.recv())
        if msg.get("id") != 9:
            continue
        result = msg.get("result", {})
        if "exceptionDetails" in result:
            # ensure_ascii：Windows 控制台是 GBK，中文/emoji 直接 print 会炸
            sys.stdout.write("EXC " + json.dumps(result["exceptionDetails"], ensure_ascii=True)[:2000] + "\n")
            ws.close()
            return 1
        value = result.get("result", {}).get("value")
        sys.stdout.write(json.dumps(value, ensure_ascii=True)[:4000] + "\n")
        ws.close()
        return 0


if __name__ == "__main__":
    sys.exit(main())
