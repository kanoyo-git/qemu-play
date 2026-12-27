#!/usr/bin/env bash
set -euo pipefail

# Builds a self-contained QemuPlay-x86_64.AppImage bundling:
#   - qemuplay (GTK4 UI)
#   - patched qemuplay-qemu 11.1.4 + libvirglrenderer 1.3.0 + QEMU private shared libs
#   - QEMU BIOS/VGA/virtio ROM firmware files
#   - icons, themes, desktop entry, and zstd CLI
#
# Usage:
#   scripts/build_appimage.sh [--container] [--skip-build] [--output dist/QemuPlay-x86_64.AppImage]
#
# Pass --container to build inside an Ubuntu 24.04 (glibc 2.39, GTK 4.14) podman container
# so the resulting AppImage runs on Ubuntu 24.04+, Mint 22+, Fedora 40+, Arch/CachyOS, Debian 13+.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

USE_CONTAINER=0
SKIP_BUILD=0
OUT_PATH="${REPO_ROOT}/dist/QemuPlay-x86_64.AppImage"
QEMU_PREFIX="${QEMUPLAY_PREFIX:-${XDG_CACHE_HOME:-${HOME}/.cache}/qemuplay/qemu}"
QEMUPLAY_MARCH="${QEMUPLAY_MARCH:-x86-64-v3}"

while [ $# -gt 0 ]; do
    case "$1" in
        --container) USE_CONTAINER=1; shift ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --output) OUT_PATH="$2"; shift 2 ;;
        -h|--help)
            sed -n '3,14p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [ "${USE_CONTAINER}" = "1" ]; then
    ENGINE="$(command -v podman || command -v docker || true)"
    if [ -z "${ENGINE}" ]; then
        echo "Error: --container requires podman or docker" >&2
        exit 1
    fi
    IMAGE_TAG="qemuplay-appimage-builder:ubuntu2404"
    CONTAINER_CACHE="${REPO_ROOT}/.work/appimage-ubuntu2404"
    mkdir -p "${CONTAINER_CACHE}/cargo" "${CONTAINER_CACHE}/target" "${CONTAINER_CACHE}/qemu-build" "${CONTAINER_CACHE}/qemu" "${REPO_ROOT}/dist"

    if ! "${ENGINE}" image exists "${IMAGE_TAG}" 2>/dev/null; then
        echo "[appimage] Building Ubuntu 24.04 builder image (${IMAGE_TAG})..."
        "${ENGINE}" build --network=host -t "${IMAGE_TAG}" - <<'DOCKERFILE'
FROM docker.io/library/ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl git pkg-config build-essential meson ninja-build \
    python3 python3-venv python3-yaml python3-tomli flex bison \
    libgtk-4-dev libglib2.0-dev libglib2.0-dev-bin libwayland-dev \
    libudev-dev liblzma-dev libbz2-dev \
    libepoxy-dev libdrm-dev libgbm-dev libvulkan-dev libpixman-1-dev \
    libslirp-dev liburing-dev libpipewire-0.3-dev libpulse-dev \
    libfdt-dev libaio-dev libcapstone-dev libsnappy-dev liblzo2-dev \
    libzstd-dev zstd xz-utils file seabios ipxe-qemu qemu-system-data \
    && rm -rf /var/lib/apt/lists/*
RUN curl --proto '=https' --tlsv1.2 -fsSL -o /tmp/rustup.sh https://sh.rustup.rs \
    && sh /tmp/rustup.sh -y --profile minimal --default-toolchain stable \
    && rm -f /tmp/rustup.sh \
    && /root/.cargo/bin/rustc --version
ENV PATH="/root/.cargo/bin:${PATH}"
DOCKERFILE
    fi

    echo "[appimage] Running build inside ${IMAGE_TAG} (QEMUPLAY_MARCH=${QEMUPLAY_MARCH})..."
    PROXY_ENV=()
    for pv in http_proxy https_proxy HTTP_PROXY HTTPS_PROXY all_proxy ALL_PROXY no_proxy NO_PROXY; do
        if [ -n "${!pv:-}" ]; then
            PROXY_ENV+=(-e "${pv}=${!pv}")
        fi
    done
    "${ENGINE}" run --rm --network=host \
        "${PROXY_ENV[@]}" \
        -v "${REPO_ROOT}:/src:Z" \
        -v "${CONTAINER_CACHE}/cargo:/root/.cargo/registry:Z" \
        -v "${CONTAINER_CACHE}/target:/build/target:Z" \
        -v "${CONTAINER_CACHE}/qemu-build:/build/qemu-build:Z" \
        -v "${CONTAINER_CACHE}/qemu:/build/qemu:Z" \
        -e "CARGO_TARGET_DIR=/build/target" \
        -e "QEMUPLAY_BUILD_ROOT=/build/qemu-build" \
        -e "QEMUPLAY_PREFIX=/build/qemu" \
        -e "QEMUPLAY_MARCH=${QEMUPLAY_MARCH}" \
        -e "RUSTFLAGS=-C target-cpu=${QEMUPLAY_MARCH}" \
        -w /src \
        "${IMAGE_TAG}" \
        bash /src/scripts/build_appimage.sh --output "/src/dist/$(basename "${OUT_PATH}")"
    exit 0
fi

cd "${REPO_ROOT}"
mkdir -p "$(dirname "${OUT_PATH}")"

TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
APP_BIN="${TARGET_DIR}/release/qemuplay"
QEMU_BIN="${QEMU_PREFIX}/bin/qemuplay-qemu"
VIRGL_LIB_DIR="${QEMU_PREFIX}/lib"

if [ "${SKIP_BUILD}" != "1" ]; then
    if [ ! -x "${QEMU_BIN}" ] || [ ! -f "${VIRGL_LIB_DIR}/libvirglrenderer.so.1" ]; then
        echo "[appimage] Building patched QEMU + virglrenderer (march=${QEMUPLAY_MARCH})..."
        QEMUPLAY_PREFIX="${QEMU_PREFIX}" QEMUPLAY_MARCH="${QEMUPLAY_MARCH}" \
            bash "${REPO_ROOT}/scripts/build_qemu_stack.sh"
    fi
    echo "[appimage] Building QemuPlay release binary..."
    cargo build --release -p qemuplay
fi

for req in "${APP_BIN}" "${QEMU_BIN}" "${VIRGL_LIB_DIR}/libvirglrenderer.so.1"; do
    if [ ! -f "${req}" ]; then
        echo "Error: missing build artifact: ${req}" >&2
        exit 1
    fi
done

STAGE="$(mktemp -d "${REPO_ROOT}/dist/.appdir-stage-XXXXXX")"
trap 'rm -rf "${STAGE}"' EXIT
APPDIR="${STAGE}/QemuPlay.AppDir"

mkdir -p \
    "${APPDIR}/usr/bin" \
    "${APPDIR}/usr/libexec/qemuplay" \
    "${APPDIR}/usr/lib/qemuplay" \
    "${APPDIR}/usr/share/qemuplay/qemu" \
    "${APPDIR}/usr/share/applications" \
    "${APPDIR}/usr/share/icons/hicolor/scalable/apps" \
    "${APPDIR}/usr/share/icons/hicolor/256x256/apps"

install -m 0755 "${APP_BIN}" "${APPDIR}/usr/bin/qemuplay"
strip --strip-unneeded "${APPDIR}/usr/bin/qemuplay" 2>/dev/null || true

if command -v zstd >/dev/null 2>&1; then
    install -m 0755 "$(command -v zstd)" "${APPDIR}/usr/bin/zstd"
fi

install -m 0755 "${QEMU_BIN}" "${APPDIR}/usr/libexec/qemuplay/qemuplay-qemu"
cp -a "${VIRGL_LIB_DIR}"/libvirglrenderer.so* "${APPDIR}/usr/lib/qemuplay/"

# Copy non-core shared libraries required by qemuplay-qemu into usr/lib/qemuplay/ so QEMU runs
# across distros without shadowing host glibc, GPU/EGL/Vulkan, Wayland/X11, GTK, or PipeWire libs.
bundle_private_libs() {
    local bin="$1"
    local lib_path base
    while IFS= read -r lib_path; do
        [ -f "${lib_path}" ] || continue
        base="$(basename "${lib_path}")"
        case "${base}" in
            linux-vdso.so*|ld-linux*.so*|\
            libc.so*|libm.so*|libmvec.so*|libdl.so*|librt.so*|libpthread.so*|libresolv.so*|libutil.so*|\
            libgcc_s.so*|libstdc++.so*|\
            libdrm*.so*|libgbm.so*|libEGL*.so*|libGL*.so*|libOpenGL*.so*|libvulkan*.so*|libepoxy.so*|\
            libwayland*.so*|libX11*.so*|libXext*.so*|libXi*.so*|libXfixes*.so*|libXcursor*.so*|\
            libXdamage*.so*|libXrandr*.so*|libXrender*.so*|libxcb*.so*|libXau*.so*|libXdmcp*.so*|libxkbcommon*.so*|\
            libglib-2.0.so*|libgobject-2.0.so*|libgio-2.0.so*|libgmodule-2.0.so*|\
            libgtk-4.so*|libpango*.so*|libcairo*.so*|libgdk_pixbuf*.so*|libharfbuzz*.so*|\
            libfontconfig*.so*|libfreetype*.so*|libfribidi*.so*|libgraphene*.so*|\
            libpipewire*.so*|libpulse*.so*|libasound*.so*|libdbus-1.so*|libsystemd*.so*|libudev.so*|\
            libz.so*|libexpat.so*|libffi.so*|libpcre2*.so*|libmount.so*|libblkid.so*|libselinux.so*|\
            libcap.so*|libgmp.so*|libnettle.so*|libhogweed.so*|libgnutls.so*|libtasn1.so*|libp11-kit.so*|\
            libidn2.so*|libunistring.so*|libbz2.so*|liblzma.so*|libseccomp.so*|libvirglrenderer.so*)
                continue
                ;;
            *)
                if [ ! -e "${APPDIR}/usr/lib/qemuplay/${base}" ]; then
                    cp -L "${lib_path}" "${APPDIR}/usr/lib/qemuplay/${base}"
                    chmod 0755 "${APPDIR}/usr/lib/qemuplay/${base}"
                fi
                ;;
        esac
    done < <(LD_LIBRARY_PATH="${VIRGL_LIB_DIR}${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}" ldd "${bin}" 2>/dev/null | awk '/=> \//{print $3}')
}
bundle_private_libs "${QEMU_BIN}"
bundle_private_libs "${VIRGL_LIB_DIR}/libvirglrenderer.so.1"

# Copy QEMU firmware ROMs (SeaBIOS, virtio/VGA BIOS, linuxboot_dma, kvmvapic).
for rom_dir in /usr/share/qemu /usr/share/seabios /usr/lib/ipxe/qemu; do
    [ -d "${rom_dir}" ] || continue
    for f in bios-256k.bin bios.bin kvmvapic.bin linuxboot_dma.bin efi-virtio.rom pxe-virtio.rom vgabios-stdvga.bin vgabios-virtio.bin vgabios-bochs-display.bin; do
        if [ -f "${rom_dir}/${f}" ] && [ ! -f "${APPDIR}/usr/share/qemuplay/qemu/${f}" ]; then
            cp -L "${rom_dir}/${f}" "${APPDIR}/usr/share/qemuplay/qemu/${f}"
        fi
    done
done

if [ ! -f "${APPDIR}/usr/share/qemuplay/qemu/bios-256k.bin" ]; then
    echo "Error: bios-256k.bin not found in /usr/share/qemu or /usr/share/seabios" >&2
    exit 1
fi

cp -a "${REPO_ROOT}/assets/icons" "${APPDIR}/usr/share/qemuplay/icons"
cp -a "${REPO_ROOT}/assets/themes" "${APPDIR}/usr/share/qemuplay/themes"
cp -f "${REPO_ROOT}/assets/icons/qemuplay-dark.svg" "${APPDIR}/usr/share/icons/hicolor/scalable/apps/qemuplay.svg"
cp -f "${REPO_ROOT}/assets/icons/hicolor/QemuPlay-256.png" "${APPDIR}/usr/share/icons/hicolor/256x256/apps/qemuplay.png"
cp -f "${REPO_ROOT}/assets/icons/hicolor/QemuPlay-256.png" "${APPDIR}/qemuplay.png"
ln -sf qemuplay.png "${APPDIR}/.DirIcon"

cat > "${APPDIR}/qemuplay.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Version=1.0
Name=QemuPlay
GenericName=Android Gaming Emulator
Comment=High-FPS KVM Android Emulator for Linux
Exec=qemuplay
Icon=qemuplay
Terminal=false
Categories=Game;Emulator;
Keywords=android;emulator;gaming;kvm;qemu;
StartupWMClass=io.github.qemuplay.QemuPlay
DESKTOP
cp -f "${APPDIR}/qemuplay.desktop" "${APPDIR}/usr/share/applications/qemuplay.desktop"

cat > "${APPDIR}/AppRun" <<'APPRUN'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"
export APPDIR="${APPDIR:-${HERE}}"
export QEMUPLAY_ASSETS_DIR="${QEMUPLAY_ASSETS_DIR:-${HERE}/usr/share/qemuplay}"
export QEMUPLAY_QEMU_BIN="${QEMUPLAY_QEMU_BIN:-${HERE}/usr/libexec/qemuplay/qemuplay-qemu}"
export QEMUPLAY_QEMU_LIB_DIR="${QEMUPLAY_QEMU_LIB_DIR:-${HERE}/usr/lib/qemuplay}"
export QEMUPLAY_QEMU_DATA_DIR="${QEMUPLAY_QEMU_DATA_DIR:-${HERE}/usr/share/qemuplay/qemu}"
export PATH="${HERE}/usr/bin:${PATH}"
exec "${HERE}/usr/bin/qemuplay" "$@"
APPRUN
chmod 0755 "${APPDIR}/AppRun"

APPIMAGETOOL="${APPIMAGETOOL:-}"
if [ -z "${APPIMAGETOOL}" ]; then
    APPIMAGETOOL="$(command -v appimagetool || true)"
fi
if [ -z "${APPIMAGETOOL}" ]; then
    TOOL_CACHE="${REPO_ROOT}/.work/tools/appimagetool-x86_64.AppImage"
    mkdir -p "$(dirname "${TOOL_CACHE}")"
    if [ ! -x "${TOOL_CACHE}" ]; then
        echo "[appimage] Downloading appimagetool-x86_64.AppImage..."
        curl -fL --retry 3 -o "${TOOL_CACHE}" \
            "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
        chmod 0755 "${TOOL_CACHE}"
    fi
    APPIMAGETOOL="${TOOL_CACHE}"
fi

echo "[appimage] Packaging ${OUT_PATH}..."
ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "${APPIMAGETOOL}" --no-appstream "${APPDIR}" "${OUT_PATH}"
chmod 0755 "${OUT_PATH}"
sha256sum "${OUT_PATH}" | awk -v base="$(basename "${OUT_PATH}")" '{print $1 "  " base}' > "${OUT_PATH}.sha256"

echo "[appimage] Done:"
ls -lh "${OUT_PATH}" "${OUT_PATH}.sha256"
cat "${OUT_PATH}.sha256"
