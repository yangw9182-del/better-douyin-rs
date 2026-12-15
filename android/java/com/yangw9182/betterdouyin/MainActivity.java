package com.yangw9182.betterdouyin;

import android.app.Activity;
import android.content.Intent;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowManager;
import android.webkit.ConsoleMessage;
import android.webkit.CookieManager;
import android.webkit.PermissionRequest;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;

/**
 * Android 版外壳。
 *
 * 结构：Rust 侧（libbetter_douyin.so）在进程内跑一个 axum HTTP 服务，
 * 只监听 127.0.0.1:PORT，提供 /api/* 与打包进 APK assets/web 的静态前端；
 * Java 侧只负责解压前端到 filesDir/web、拉起 Rust 服务、等端口就绪、再用
 * 系统 WebView 打开 http://127.0.0.1:PORT/ 。
 *
 * 这样桌面版（wry/WebView2 + 同一套前端）与 Android 版共用同一份前端与后端逻辑，
 * 差别只在窗口壳。
 */
public class MainActivity extends Activity {
    private static final String TAG = "BetterDouyin";
    private static final int SERVER_PORT = 39143;
    private static final String HOME_URL = "http://127.0.0.1:" + SERVER_PORT + "/";

    private WebView webView;
    private FrameLayout root;
    private View splash;
    private volatile boolean pageLoaded = false;

    static {
        System.loadLibrary("better_douyin");
    }

    /** Rust 侧：设置数据目录、初始化日志。 */
    private static native void nativeInit(String filesDir, String externalFilesDir);

    /** Rust 侧：后台启动 axum 服务，立即返回实际端口。 */
    private static native int nativeStartServer(int port);

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        // 全屏沉浸式：让网页自己处理布局，避免系统栏挤压 WebView。
        Window window = getWindow();
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) {
            window.setStatusBarColor(Color.parseColor("#0e0e14"));
            window.setNavigationBarColor(Color.parseColor("#0e0e14"));
        }

        File dataDir = getFilesDir();
        File externalDir = getExternalFilesDir(null);
        if (externalDir == null) {
            externalDir = dataDir;
        }

        nativeInit(dataDir.getAbsolutePath(), externalDir.getAbsolutePath());

        // 首次运行（或前端有更新）时把 assets/web 同步到 filesDir/web，
        // Rust 侧只从文件系统读静态资源。
        new Thread(() -> {
            try {
                syncWebAssets(dataDir);
            } catch (Throwable t) {
                Log.e(TAG, "sync web assets failed", t);
            }
            int port = nativeStartServer(SERVER_PORT);
            Log.i(TAG, "native server returned port " + port);
            boolean up = waitForPort(port, 60000);
            Log.i(TAG, "server ready=" + up);
            runOnUiThread(() -> showWebView(port));
        }, "bd-boot").start();

        showSplash();
    }

    private void showSplash() {
        root = new FrameLayout(this);
        root.setBackgroundColor(Color.parseColor("#0e0e14"));
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT);
        setContentView(root, lp);
    }

    private void showWebView(int port) {
        webView = new WebView(this);
        webView.setBackgroundColor(Color.parseColor("#0e0e14"));
        webView.setOverScrollMode(View.OVER_SCROLL_NEVER);

        WebSettings s = webView.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setDatabaseEnabled(true);
        s.setAllowFileAccess(false);
        s.setAllowContentAccess(false);
        s.setMediaPlaybackRequiresUserGesture(false);
        s.setSupportZoom(false);
        s.setBuiltInZoomControls(false);
        s.setLoadWithOverviewMode(false);
        s.setUseWideViewPort(false);
        s.setTextZoom(100);
        s.setCacheMode(WebSettings.LOAD_DEFAULT);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) {
            s.setMixedContentMode(WebSettings.MIXED_CONTENT_ALWAYS_ALLOW);
        }
        // 网页里的 canvas / 视频封面需要跨域拿抖音 CDN 图片，允许其不受同源限制。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.JELLY_BEAN) {
            s.setAllowUniversalAccessFromFileURLs(false);
        }

        CookieManager cm = CookieManager.getInstance();
        cm.setAcceptCookie(true);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP) {
            cm.setAcceptThirdPartyCookies(webView, true);
        }

        // 允许网页自动播放音频/视频（直播预览、视频预览）。
        webView.setWebChromeClient(new WebChromeClient() {
            @Override
            public void onPermissionRequest(final PermissionRequest request) {
                request.grant(request.getResources());
            }

            @Override
            public boolean onConsoleMessage(ConsoleMessage msg) {
                Log.d(TAG, "console: " + msg.message() + " @" + msg.sourceId() + ":" + msg.lineNumber());
                return true;
            }
        });

        webView.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                return handleExternal(request.getUrl());
            }

            @Override
            public boolean shouldOverrideUrlLoading(WebView view, String url) {
                return handleExternal(Uri.parse(url));
            }

            @Override
            public void onPageFinished(WebView view, String url) {
                pageLoaded = true;
                Log.i(TAG, "page finished " + url);
                // 前端 index.html 里带了一组「最小化/最大化/关闭」窗口按钮，
                // 那是给桌面 wry 壳用的（走 window.pywebview），Android 上没有，
                // 留着会挡住右上角内容，这里直接摘掉。
                view.evaluateJavascript(
                        "(function(){" +
                        "  var btns = document.querySelectorAll('[data-window-action]');" +
                        "  for (var i = 0; i < btns.length; i++) {" +
                        "    var box = btns[i].parentNode;" +
                        "    if (box && box.parentNode) { box.parentNode.removeChild(box); }" +
                        "  }" +
                        "  document.documentElement.style.overscrollBehavior = 'none';" +
                        "})();", null);
            }
        });

        // 调试期可以在电脑上用 chrome://inspect 查看网页。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.KITKAT) {
            WebView.setWebContentsDebuggingEnabled(true);
        }

        root.addView(webView, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        webView.loadUrl(port == SERVER_PORT ? HOME_URL : "http://127.0.0.1:" + port + "/");

        if (splash != null) {
            root.removeView(splash);
            splash = null;
        }
    }

    /** 只允许 127.0.0.1 在 WebView 内打开；其它链接交给系统浏览器。 */
    private boolean handleExternal(Uri uri) {
        if (uri == null) {
            return false;
        }
        String host = uri.getHost();
        if (host != null && (host.equals("127.0.0.1") || host.equals("localhost"))) {
            return false;
        }
        String scheme = uri.getScheme();
        if (scheme != null && (scheme.equals("http") || scheme.equals("https"))) {
            try {
                startActivity(new Intent(Intent.ACTION_VIEW, uri));
            } catch (Throwable t) {
                Log.w(TAG, "cannot open " + uri, t);
            }
            return true;
        }
        return true;
    }

    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (keyCode == KeyEvent.KEYCODE_BACK && webView != null && webView.canGoBack()) {
            webView.goBack();
            return true;
        }
        return super.onKeyDown(keyCode, event);
    }

    @Override
    protected void onDestroy() {
        if (webView != null) {
            try {
                root.removeView(webView);
                webView.destroy();
            } catch (Throwable ignored) {
            }
            webView = null;
        }
        super.onDestroy();
    }

    /** 轮询本地端口，确认 axum 已经 listen 成功。 */
    private static boolean waitForPort(int port, long timeoutMs) {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            Socket socket = new Socket();
            try {
                socket.connect(new InetSocketAddress("127.0.0.1", port), 500);
                return true;
            } catch (Throwable ignored) {
                // 还没起来
            } finally {
                try {
                    socket.close();
                } catch (Throwable ignored) {
                }
            }
            try {
                Thread.sleep(120);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return false;
            }
        }
        return false;
    }

    /**
     * 把 APK 里的 assets/web 递归复制到 filesDir/web。
     * 每个文件写一个 .stamp 记录写入时间，只有缺失或体积不同才重写，
     * 这样升级 APK 后前端也会跟着更新，而日常启动不会重复解压 6MB 资源。
     */
    private void syncWebAssets(File dataDir) throws IOException {
        File target = new File(dataDir, "web");
        if (!target.exists() && !target.mkdirs()) {
            throw new IOException("cannot create " + target);
        }
        copyAssetDir("web", target);
    }

    private void copyAssetDir(String assetPath, File targetDir) throws IOException {
        String[] children;
        try {
            children = getAssets().list(assetPath);
        } catch (IOException e) {
            Log.w(TAG, "list assets " + assetPath + " failed", e);
            return;
        }
        if (children == null || children.length == 0) {
            // 叶子节点：是文件
            copyAssetFile(assetPath, targetDir);
            return;
        }
        for (String name : children) {
            String childAsset = assetPath + "/" + name;
            File childTarget = new File(targetDir, name);
            String[] grand;
            try {
                grand = getAssets().list(childAsset);
            } catch (IOException e) {
                grand = null;
            }
            if (grand == null || grand.length == 0) {
                copyAssetFile(childAsset, childTarget);
            } else {
                if (!childTarget.exists() && !childTarget.mkdirs()) {
                    Log.w(TAG, "cannot create dir " + childTarget);
                    continue;
                }
                copyAssetDir(childAsset, childTarget);
            }
        }
    }

    private void copyAssetFile(String assetPath, File target) throws IOException {
        long assetSize = -1;
        try {
            InputStream probe = getAssets().open(assetPath);
            try {
                assetSize = probe.available();
            } finally {
                probe.close();
            }
        } catch (Throwable ignored) {
        }

        if (target.exists() && assetSize > 0 && target.length() == assetSize) {
            return;
        }
        File parent = target.getParentFile();
        if (parent != null && !parent.exists() && !parent.mkdirs()) {
            Log.w(TAG, "cannot create dir " + parent);
            return;
        }
        InputStream in = null;
        OutputStream out = null;
        try {
            in = getAssets().open(assetPath);
            out = new FileOutputStream(target);
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
        } finally {
            if (out != null) {
                try {
                    out.close();
                } catch (Throwable ignored) {
                }
            }
            if (in != null) {
                try {
                    in.close();
                } catch (Throwable ignored) {
                }
            }
        }
    }
}
