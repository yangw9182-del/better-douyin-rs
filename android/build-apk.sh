#!/usr/bin/env bash
# 构建 better-douyin Android APK（不依赖 Gradle / Android Gradle Plugin）。
#
# 产出：android/build/better-douyin-android-<abi>.apk
#
# 依赖（由 .github/workflows/android.yml 安装）：
#   - Rust 目标 aarch64-linux-android / armv7-linux-androideabi / x86_64-linux-android
#   - Android SDK：platforms;android-34、build-tools;35.0.0、platform-tools
#   - Android NDK（自动从 $ANDROID_NDK_HOME / $ANDROID_HOME/ndk/* 定位）
#   - JDK 17（javac / keytool）
#   - python3
#
# 不依赖 cargo-ndk：直接用 NDK 的 clang 作为 linker / CC，逐个 target
# `cargo build --release --lib`，再把 .so 摆到 jniLibs/<abi>/。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AND="$ROOT/android"
BUILD="$AND/build"
ABIS=("arm64-v8a" "armeabi-v7a" "x86_64")
MIN_SDK=24
TARGET_SDK=34
VERSION_NAME="0.1.0"
VERSION_CODE="1"

: "${ANDROID_HOME:?需要设置 ANDROID_HOME}"
SDK="$ANDROID_HOME"
BUILD_TOOLS="$(ls -d "$SDK"/build-tools/* 2>/dev/null | sort -V | tail -n1)"
PLATFORM_JAR="$(ls -d "$SDK"/platforms/android-*/android.jar 2>/dev/null | sort -V | tail -n1)"
if [[ -z "${BUILD_TOOLS:-}" || -z "${PLATFORM_JAR:-}" ]]; then
  echo "找不到 build-tools 或 android.jar（ANDROID_HOME=$SDK）" >&2
  exit 1
fi
AAPT2="$BUILD_TOOLS/aapt2"
D8="$BUILD_TOOLS/d8"
ZIPALIGN="$BUILD_TOOLS/zipalign"
APKSIGNER="$BUILD_TOOLS/apksigner"

echo "== SDK =="
echo "  ANDROID_HOME = $SDK"
echo "  build-tools  = $BUILD_TOOLS"
echo "  android.jar  = $PLATFORM_JAR"

rm -rf "$BUILD"
mkdir -p "$BUILD/classes" "$BUILD/dex" "$BUILD/unsigned" "$BUILD/assets/web"

# ---------------------------------------------------------------- 1. 前端资源
echo "== 复制前端 web/ 到 assets =="
if [[ ! -f "$ROOT/web/index.html" ]]; then
  echo "缺少 web/index.html，请先构建前端" >&2
  exit 1
fi
# 排除仓库里遗留的 .bak_* 备份文件，控制 APK 体积。
tar -C "$ROOT/web" --exclude='*.bak_*' --exclude='*.bak' -cf - . | tar -C "$BUILD/assets/web" -xf -
du -sh "$BUILD/assets/web"

# ---------------------------------------------------------------- 2. Rust .so
echo "== 用 NDK clang 交叉编译 libbetter_douyin.so =="

NDK="${ANDROID_NDK_HOME:-}"
if [[ -z "$NDK" ]]; then
  NDK="$(ls -d "$SDK"/ndk/* 2>/dev/null | sort -V | tail -n1)"
fi
if [[ -z "$NDK" || ! -d "$NDK" ]]; then
  echo "找不到 Android NDK（ANDROID_NDK_HOME=$ANDROID_NDK_HOME）" >&2
  exit 1
fi
HOST_TAG="linux-x86_64"
case "$(uname -s)" in
  Darwin) HOST_TAG="darwin-x86_64" ;;
esac
NDK_BIN="$NDK/toolchains/llvm/prebuilt/$HOST_TAG/bin"
if [[ ! -d "$NDK_BIN" ]]; then
  echo "找不到 NDK 工具链目录 $NDK_BIN" >&2
  exit 1
fi
export PATH="$NDK_BIN:$PATH"
echo "  NDK          = $NDK"
echo "  NDK_BIN      = $NDK_BIN"

# ABI -> (rust target, clang 前缀)
abi_target() {
  case "$1" in
    arm64-v8a) echo "aarch64-linux-android aarch64-linux-android" ;;
    armeabi-v7a) echo "armv7-linux-androideabi armv7a-linux-androideabi" ;;
    x86_64) echo "x86_64-linux-android x86_64-linux-android" ;;
    *) echo "未知 ABI: $1" >&2; exit 1 ;;
  esac
}

cd "$ROOT"
for abi in "${ABIS[@]}"; do
  read -r tgt clang_prefix <<< "$(abi_target "$abi")"
  clang="$NDK_BIN/${clang_prefix}${MIN_SDK}-clang"
  if [[ ! -x "$clang" ]]; then
    echo "缺少 clang: $clang" >&2
    exit 1
  fi
  env_name="${tgt//-/_}"
  linker_var="CARGO_TARGET_$(echo "$tgt" | tr 'a-z-' 'A-Z_')_LINKER"
  echo "-- $abi ($tgt)"
  env "$linker_var=$clang" \
      "CC_$env_name=$clang" \
      "AR_$env_name=$NDK_BIN/llvm-ar" \
      cargo build --release --lib --target "$tgt"
  so="target/$tgt/release/libbetter_douyin.so"
  if [[ ! -f "$so" ]]; then
    echo "缺少 $so" >&2
    exit 1
  fi
  # ★ 兜底校验：release profile 里有 `strip = true`，如果哪天链接器把动态符号
  # 一起剥掉，App 会在 System.loadLibrary 处 UnsatisfiedLinkError 崩溃，
  # 而那种崩溃在 CI 里看不见。这里强制确认两个 JNI 入口还在 .dynsym 里。
  if ! "$NDK_BIN/llvm-nm" -D --defined-only "$so" | grep -q "Java_com_yangw9182_betterdouyin_MainActivity_nativeInit"; then
    echo "$so 缺少 JNI 导出符号（被 strip 掉了？）" >&2
    "$NDK_BIN/llvm-nm" -D --defined-only "$so" | head -20 >&2
    exit 1
  fi
  mkdir -p "$BUILD/jniLibs/$abi"
  cp "$so" "$BUILD/jniLibs/$abi/libbetter_douyin.so"
  echo "  $abi -> $(du -h "$BUILD/jniLibs/$abi/libbetter_douyin.so" | cut -f1)"
done

# ---------------------------------------------------------------- 3. java -> dex
echo "== 编译 Java 外壳 =="
find "$AND/java" -name '*.java' > "$BUILD/sources.txt"
# --release 比 -source/-target 干净：不依赖宿主的 bootclasspath。
javac -nowarn -encoding UTF-8 --release 11 \
  -classpath "$PLATFORM_JAR" -d "$BUILD/classes" @"$BUILD/sources.txt"

"$D8" --min-api "$MIN_SDK" --lib "$PLATFORM_JAR" \
  --output "$BUILD/dex" \
  $(find "$BUILD/classes" -name '*.class' -print)

# ---------------------------------------------------------------- 4. aapt2 link
echo "== aapt2 link 生成资源骨架 =="
# 让 aapt2 使用构建变量里的版本号。
cp "$AND/AndroidManifest.xml" "$BUILD/AndroidManifest.xml"
# 图标等资源：先 compile 成 flat 再把 zip 交给 link；没有 res/ 时跳过。
RES_ARGS=()
if [[ -d "$AND/res" ]]; then
  "$AAPT2" compile --dir "$AND/res" -o "$BUILD/res.zip"
  RES_ARGS=(-R "$BUILD/res.zip")
  echo "  资源: $(du -h "$BUILD/res.zip" | cut -f1)"
fi
"$AAPT2" link \
  -o "$BUILD/unsigned/base.apk" \
  -I "$PLATFORM_JAR" \
  --manifest "$BUILD/AndroidManifest.xml" \
  -A "$BUILD/assets" \
  "${RES_ARGS[@]}" \
  --min-sdk-version "$MIN_SDK" \
  --target-sdk-version "$TARGET_SDK" \
  --version-code "$VERSION_CODE" \
  --version-name "$VERSION_NAME" \
  --auto-add-overlay

# ---------------------------------------------------------------- 5. 注入 dex + so
echo "== 注入 classes.dex 与 native 库 =="
python3 - "$BUILD" "${ABIS[@]}" <<'PY'
import os, sys, zipfile

build = sys.argv[1]
abis = sys.argv[2:]
base = os.path.join(build, "unsigned", "base.apk")
out = os.path.join(build, "unsigned", "app.apk")
dex = os.path.join(build, "dex", "classes.dex")

# aapt2 产出的 apk 里已有 resources.arsc / AndroidManifest.xml / assets。
# 这里把 classes.dex 与 lib/<abi>/*.so 追加进去。
# ★ writestr 传 ZipInfo 会沿用原条目的 compress_type：resources.arsc 必须是
# STORED（targetSdk>=30 时压缩过的 arsc 会导致 INSTALL_PARSE_FAILED），
# 所以这里绝不能统一改成 DEFLATED。
with zipfile.ZipFile(base) as zin, zipfile.ZipFile(out, "w") as zout:
    for item in zin.infolist():
        zout.writestr(item, zin.read(item.filename))
    with open(dex, "rb") as f:
        zout.writestr(zipfile.ZipInfo("classes.dex"), f.read(), zipfile.ZIP_DEFLATED)
    for abi in abis:
        so = os.path.join(build, "jniLibs", abi, "libbetter_douyin.so")
        with open(so, "rb") as f:
            zout.writestr(zipfile.ZipInfo(f"lib/{abi}/libbetter_douyin.so"),
                          f.read(), zipfile.ZIP_DEFLATED)
print("wrote", out, os.path.getsize(out), "bytes")
PY

# ---------------------------------------------------------------- 6. 按 ABI 拆包 + 对齐 + 签名
echo "== 生成 debug keystore（缓存后可复用） =="
KS="$AND/debug.keystore"
if [[ ! -f "$KS" ]]; then
  keytool -genkeypair -v \
    -keystore "$KS" -storepass android -keypass android \
    -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10950 \
    -dname "CN=Android Debug,O=Android,C=US" >/dev/null 2>&1
fi

# 注意顺序：先拆包/挑 so，再 zipalign，最后签名。
# 拆包会重写 zip、打乱偏移，所以对齐必须放在拆包之后（反之会被破坏）。
build_one() {
  local src="$1" out="$2" abi="$3"
  python3 - "$src" "$out" "$abi" <<'PY'
import sys, zipfile
src, dst, abi = sys.argv[1], sys.argv[2], sys.argv[3]
# abi 为空 = universal 包，三种 ABI 全留（keep 为空串时任何 lib 都算命中）。
keep = f"lib/{abi}/" if abi else ""
with zipfile.ZipFile(src) as zin, zipfile.ZipFile(dst, "w") as zout:
    for item in zin.infolist():
        if item.filename.startswith("lib/") and keep and not item.filename.startswith(keep):
            continue
        zout.writestr(item, zin.read(item.filename))
PY
  "$ZIPALIGN" -f 4 "$out" "$out.aligned"
  mv "$out.aligned" "$out"
  "$APKSIGNER" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
    --ks-key-alias androiddebugkey "$out"
  "$APKSIGNER" verify "$out" >/dev/null
  echo "  -> $out ($(du -h "$out" | cut -f1))"
}

for abi in "${ABIS[@]}"; do
  build_one "$BUILD/unsigned/app.apk" "$BUILD/better-douyin-android-${abi}.apk" "$abi"
done

# 另外产出一个通用包（三种 ABI 都在里面），方便一次安装。
build_one "$BUILD/unsigned/app.apk" "$BUILD/better-douyin-android-universal.apk" ""

echo
echo "构建完成："
ls -la "$BUILD"/*.apk
