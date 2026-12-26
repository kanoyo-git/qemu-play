#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
SDK_ROOT="${ANDROID_SDK_ROOT:-$HOME/.local/android-sdk}"
NDK_DIR="${ANDROID_NDK_HOME:-}"
if [[ -z "$NDK_DIR" ]]; then
    NDK_DIR="$(find "$SDK_ROOT/ndk" -maxdepth 1 -mindepth 1 -type d | sort -V | tail -n 1)"
fi
BUILD_TOOLS_DIR="$(find "$SDK_ROOT/build-tools" -maxdepth 1 -mindepth 1 -type d | sort -V | tail -n 1)"
PLATFORM_DIR="$(find "$SDK_ROOT/platforms" -maxdepth 1 -mindepth 1 -type d | sort -V | tail -n 1)"

TOOLCHAIN_BIN="$NDK_DIR/toolchains/llvm/prebuilt/linux-x86_64/bin"
ARM64_CXX="$TOOLCHAIN_BIN/aarch64-linux-android33-clang++"
X86_64_CXX="$TOOLCHAIN_BIN/x86_64-linux-android33-clang++"
AAPT2="$BUILD_TOOLS_DIR/aapt2"
D8="$BUILD_TOOLS_DIR/d8"
ZIPALIGN="$BUILD_TOOLS_DIR/zipalign"
APKSIGNER="$BUILD_TOOLS_DIR/apksigner"
ANDROID_JAR="$PLATFORM_DIR/android.jar"

for tool in "$ARM64_CXX" "$X86_64_CXX" "$AAPT2" "$D8" "$ZIPALIGN" "$APKSIGNER" "$ANDROID_JAR"; do
    if [[ ! -e "$tool" ]]; then
        echo "Missing required Android SDK/NDK tool: $tool" >&2
        exit 1
    fi
done

OUT_ROOT="$HOME/.cache/qemuplay/bench/teto_vm"
BIN_DIR="$OUT_ROOT/bin"
BUILD_DIR="$OUT_ROOT/build"
mkdir -p "$BIN_DIR" "$BUILD_DIR/classes" "$BUILD_DIR/dex" "$BUILD_DIR/apk_stage/lib/arm64-v8a"

COMMON_CXXFLAGS=(
    -std=c++20
    -O2
    -Wall
    -Wextra
    -Wno-unused-parameter
    -static-libstdc++
)

echo "[1/5] Compiling arm64-v8a JNI library -> $BIN_DIR/libtetobench.so"
"$ARM64_CXX" "${COMMON_CXXFLAGS[@]}" \
    -fPIC -shared \
    -Wl,-z,max-page-size=16384 \
    "$SCRIPT_DIR/android_bench.cc" \
    -llog -lm \
    -o "$BIN_DIR/libtetobench.so"

echo "[2/5] Compiling x86_64 native CLI -> $BIN_DIR/tetobench_x86_64"
"$X86_64_CXX" "${COMMON_CXXFLAGS[@]}" \
    -fPIE -pie \
    -DTETO_BENCH_STANDALONE_MAIN \
    "$SCRIPT_DIR/android_bench.cc" \
    -llog -lm \
    -o "$BIN_DIR/tetobench_x86_64"

echo "[3/5] Compiling BenchActivity.java -> classes.dex"
rm -rf "$BUILD_DIR/classes" "$BUILD_DIR/dex"
mkdir -p "$BUILD_DIR/classes" "$BUILD_DIR/dex"
javac -source 11 -target 11 \
    -Xlint:-options \
    -classpath "$ANDROID_JAR" \
    -d "$BUILD_DIR/classes" \
    "$SCRIPT_DIR/BenchActivity.java"

"$D8" \
    --min-api 28 \
    --lib "$ANDROID_JAR" \
    --output "$BUILD_DIR/dex" \
    "$BUILD_DIR/classes/com/qemuplay/tetobench/"*.class

echo "[4/5] Packaging APK with aapt2 + zipalign"
UNALIGNED_APK="$BUILD_DIR/tetobench_unaligned.apk"
ALIGNED_APK="$BUILD_DIR/tetobench_aligned.apk"
FINAL_APK="$BIN_DIR/tetobench.apk"
rm -f "$UNALIGNED_APK" "$ALIGNED_APK" "$FINAL_APK"

"$AAPT2" link \
    -I "$ANDROID_JAR" \
    --manifest "$SCRIPT_DIR/AndroidManifest.xml" \
    --min-sdk-version 28 \
    --target-sdk-version 33 \
    -o "$UNALIGNED_APK"

cp -f "$BUILD_DIR/dex/classes.dex" "$BUILD_DIR/apk_stage/classes.dex"
cp -f "$BIN_DIR/libtetobench.so" "$BUILD_DIR/apk_stage/lib/arm64-v8a/libtetobench.so"

python3 - "$UNALIGNED_APK" "$BUILD_DIR/apk_stage/classes.dex" "$BUILD_DIR/apk_stage/lib/arm64-v8a/libtetobench.so" <<'PYEOF'
import sys, zipfile

apk_path, dex_path, so_path = sys.argv[1:4]
with zipfile.ZipFile(apk_path, "a") as zf:
    zf.write(dex_path, "classes.dex", compress_type=zipfile.ZIP_DEFLATED)
    zf.write(so_path, "lib/arm64-v8a/libtetobench.so", compress_type=zipfile.ZIP_STORED)
PYEOF

"$ZIPALIGN" -P 16 -f 4 "$UNALIGNED_APK" "$ALIGNED_APK"

echo "[5/5] Signing APK -> $FINAL_APK"
KEYSTORE="$BUILD_DIR/debug.keystore"
if [[ ! -f "$KEYSTORE" ]]; then
    keytool -genkeypair -v \
        -keystore "$KEYSTORE" \
        -storepass android \
        -keypass android \
        -alias tetobench \
        -keyalg RSA \
        -keysize 2048 \
        -validity 10000 \
        -dname "CN=TetoBench,OU=QemuPlay,O=QemuPlay,L=Local,ST=Local,C=US" >/dev/null 2>&1
fi

"$APKSIGNER" sign \
    --v2-signing-enabled true \
    --v3-signing-enabled true \
    --ks "$KEYSTORE" \
    --ks-key-alias tetobench \
    --ks-pass pass:android \
    --key-pass pass:android \
    --out "$FINAL_APK" \
    "$ALIGNED_APK"

"$APKSIGNER" verify --verbose "$FINAL_APK" | grep -E "Verifies|Verified using"
"$AAPT2" dump badging "$FINAL_APK" | grep -E "package:|launchable-activity:|native-code:"
ls -lh "$BIN_DIR/libtetobench.so" "$BIN_DIR/tetobench_x86_64" "$FINAL_APK"
