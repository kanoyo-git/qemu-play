#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IME_DIR="${ROOT_DIR}/assets/ime"
OUT_APK="${IME_DIR}/QemuPlayIME.apk"

ANDROID_SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-${HOME}/.local/android-sdk}}"
BUILD_TOOLS="$(find "${ANDROID_SDK}/build-tools" -maxdepth 1 -mindepth 1 -type d | sort -V | tail -n 1)"
PLATFORM_JAR="$(find "${ANDROID_SDK}/platforms" -maxdepth 2 -name android.jar | sort -V | tail -n 1)"

JAVAC_BIN="${JAVAC_BIN:-$(command -v javac || echo "${HOME}/.local/bin/javac")}"
export PATH="$(dirname "${JAVAC_BIN}"):${PATH}"
KEYTOOL_BIN="${KEYTOOL_BIN:-$(command -v keytool || echo "${HOME}/.local/bin/keytool")}"
AAPT2="${BUILD_TOOLS}/aapt2"
D8="${BUILD_TOOLS}/d8"
ZIPALIGN="${BUILD_TOOLS}/zipalign"
APKSIGNER="${BUILD_TOOLS}/apksigner"

for tool in "${JAVAC_BIN}" "${AAPT2}" "${D8}" "${APKSIGNER}"; do
    if [ ! -x "${tool}" ]; then
        echo "Missing required build tool: ${tool}" >&2
        exit 1
    fi
done
if [ ! -f "${PLATFORM_JAR}" ]; then
    echo "Missing android.jar under ${ANDROID_SDK}/platforms" >&2
    exit 1
fi

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

mkdir -p "${WORK}/res_flat" "${WORK}/gen" "${WORK}/classes" "${WORK}/dex"

"${AAPT2}" compile --dir "${IME_DIR}/res" -o "${WORK}/res_flat/res.zip"
"${AAPT2}" link \
    -o "${WORK}/unsigned.apk" \
    -I "${PLATFORM_JAR}" \
    --manifest "${IME_DIR}/AndroidManifest.xml" \
    --java "${WORK}/gen" \
    --min-sdk-version 30 \
    --target-sdk-version 34 \
    "${WORK}/res_flat/res.zip"

"${JAVAC_BIN}" \
    --release 11 \
    -classpath "${PLATFORM_JAR}" \
    -d "${WORK}/classes" \
    "${IME_DIR}/src/com/qemuplay/ime/HostKeyboardService.java"

find "${WORK}/classes" -name '*.class' -print0 | xargs -0 \
    "${D8}" --min-api 30 --lib "${PLATFORM_JAR}" --output "${WORK}/dex"

(
    cd "${WORK}/dex"
    python3 - "${WORK}/unsigned.apk" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'a', compression=zipfile.ZIP_DEFLATED) as zf:
    zf.write('classes.dex', 'classes.dex')
PY
)

ALIGNED_APK="${WORK}/aligned.apk"
if [ -x "${ZIPALIGN}" ]; then
    "${ZIPALIGN}" -f 4 "${WORK}/unsigned.apk" "${ALIGNED_APK}"
else
    cp "${WORK}/unsigned.apk" "${ALIGNED_APK}"
fi

KEYSTORE="${WORK}/qp_ime.p12"
"${KEYTOOL_BIN}" -genkeypair \
    -keystore "${KEYSTORE}" \
    -storetype PKCS12 \
    -storepass qemuplay \
    -keypass qemuplay \
    -alias qemuplay_ime \
    -keyalg RSA \
    -keysize 2048 \
    -validity 10000 \
    -dname "CN=QemuPlay IME, O=QemuPlay" >/dev/null 2>&1

"${APKSIGNER}" sign \
    --ks "${KEYSTORE}" \
    --ks-type PKCS12 \
    --ks-pass pass:qemuplay \
    --key-pass pass:qemuplay \
    --ks-key-alias qemuplay_ime \
    --v1-signing-enabled true \
    --v2-signing-enabled true \
    --out "${OUT_APK}" \
    "${ALIGNED_APK}"

"${APKSIGNER}" verify "${OUT_APK}"
ls -lh "${OUT_APK}"
