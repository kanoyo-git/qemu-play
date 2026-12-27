#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
PATCH_DIR="${REPO_ROOT}/patches"

PREFIX="${QEMUPLAY_PREFIX:-${XDG_CACHE_HOME:-${HOME}/.cache}/qemuplay/qemu}"
BUILD_ROOT="${QEMUPLAY_BUILD_ROOT:-${XDG_CACHE_HOME:-${HOME}/.cache}/qemuplay/qemu-build}"

VIRGL_VER="1.3.0"
VIRGL_TARBALL_URL="https://gitlab.freedesktop.org/virgl/virglrenderer/-/archive/${VIRGL_VER}/virglrenderer-${VIRGL_VER}.tar.gz"
VIRGL_PATCH="${PATCH_DIR}/virglrenderer-${VIRGL_VER}-qemuplay.patch"
VIRGL_SRC="${VIRGL_SRC:-${BUILD_ROOT}/virglrenderer-${VIRGL_VER}}"

QEMU_VER="11.1.4"
QEMU_TARBALL_URL="https://download.qemu.org/qemu-${QEMU_VER}.tar.xz"
QEMU_PATCH="${PATCH_DIR}/qemu-${QEMU_VER}-qemuplay.patch"
QEMU_SRC="${QEMU_SRC:-${BUILD_ROOT}/qemu-${QEMU_VER}}"

if ! command -v meson >/dev/null 2>&1 || ! command -v ninja >/dev/null 2>&1; then
    UV_BIN="$(command -v uv || true)"
    if [ -z "${UV_BIN}" ] && [ -x "${HOME}/.local/bin/uv" ]; then
        UV_BIN="${HOME}/.local/bin/uv"
    fi
    if [ -n "${UV_BIN}" ]; then
        VENV_DIR="${BUILD_ROOT}/venv"
        if [ ! -x "${VENV_DIR}/bin/meson" ] || [ ! -x "${VENV_DIR}/bin/ninja" ] || ! "${VENV_DIR}/bin/python" -c "import yaml" >/dev/null 2>&1; then
            echo "[qp-qemu-stack] Bootstrapping meson, ninja, and pyyaml in ${VENV_DIR}..."
            mkdir -p "${BUILD_ROOT}"
            "${UV_BIN}" venv "${VENV_DIR}" --allow-existing
            if ! "${UV_BIN}" pip install --offline --python "${VENV_DIR}/bin/python" meson ninja pyyaml; then
                "${UV_BIN}" pip install --python "${VENV_DIR}/bin/python" meson ninja pyyaml
            fi
        fi
        export PATH="${VENV_DIR}/bin:${PATH}"
    fi
fi

# Some cached Arch builds already have glib2-devel unpacked locally.
if ! command -v gdbus-codegen >/dev/null && [ -x "${BUILD_ROOT}/glib2-devel/usr/bin/gdbus-codegen" ]; then
    export PATH="${BUILD_ROOT}/glib2-devel/usr/bin:${PATH}"
fi

for tool in cc meson ninja pkg-config gdbus-codegen strip git curl tar; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "[qp-qemu-stack] Missing required tool: ${tool}" >&2
        exit 1
    fi
done

for patch_file in "${VIRGL_PATCH}" "${QEMU_PATCH}"; do
    if [ ! -f "${patch_file}" ]; then
        echo "[qp-qemu-stack] Missing patch file: ${patch_file}" >&2
        exit 1
    fi
done

fetch_and_extract() {
    local url="$1"
    local archive_name="$2"
    local dest_dir="$3"
    local archive_path="${BUILD_ROOT}/${archive_name}"

    if [ -d "${dest_dir}" ]; then
        return 0
    fi

    mkdir -p "${BUILD_ROOT}"
    if [ ! -f "${archive_path}" ]; then
        echo "[qp-qemu-stack] Downloading ${url}..."
        curl -fL --retry 3 -o "${archive_path}" "${url}"
    fi

    echo "[qp-qemu-stack] Extracting ${archive_name}..."
    local tmp_extract
    tmp_extract="$(mktemp -d "${BUILD_ROOT}/.extract-XXXXXX")"
    tar -xf "${archive_path}" --strip-components=1 -C "${tmp_extract}"
    mv "${tmp_extract}" "${dest_dir}"
    if [ ! -d "${dest_dir}" ]; then
        echo "[qp-qemu-stack] Expected extracted directory not found: ${dest_dir}" >&2
        exit 1
    fi
}

apply_patch_idempotent() {
    local src_dir="$1"
    local patch_file="$2"
    local label="$3"
    local applied_copy="${src_dir}/.qp-applied.patch"
    local ceiling=""
    if [ ! -d "${src_dir}/.git" ]; then
        ceiling="$(dirname "${src_dir}")"
    fi

    if (cd "${src_dir}" && GIT_CEILING_DIRECTORIES="${ceiling}" git apply --reverse --check "${patch_file}" >/dev/null 2>&1); then
        echo "[qp-qemu-stack] Patch already applied: ${label}"
        cp "${patch_file}" "${applied_copy}" 2>/dev/null || true
        return 0
    fi

    if (cd "${src_dir}" && GIT_CEILING_DIRECTORIES="${ceiling}" git apply --check "${patch_file}" >/dev/null 2>&1); then
        echo "[qp-qemu-stack] Applying patch: ${label}"
        (cd "${src_dir}" && GIT_CEILING_DIRECTORIES="${ceiling}" git apply "${patch_file}")
        cp "${patch_file}" "${applied_copy}" 2>/dev/null || true
        return 0
    fi

    # Cached build trees may already have an older QemuPlay patch applied.
    if [ -f "${applied_copy}" ] &&
       (cd "${src_dir}" && GIT_CEILING_DIRECTORIES="${ceiling}" git apply --reverse --check "${applied_copy}" >/dev/null 2>&1); then
        echo "[qp-qemu-stack] Reverting previous patch and applying updated: ${label}"
        (cd "${src_dir}" && GIT_CEILING_DIRECTORIES="${ceiling}" git apply --reverse "${applied_copy}" && GIT_CEILING_DIRECTORIES="${ceiling}" git apply "${patch_file}")
        cp "${patch_file}" "${applied_copy}" 2>/dev/null || true
        return 0
    fi

    # For managed Git trees under BUILD_ROOT with a clean upstream HEAD,
    # verify the updated patch against HEAD before resetting tracked files.
    case "${src_dir}" in
        "${BUILD_ROOT}"/*)
            if [ -d "${src_dir}/.git" ]; then
                if (
                    stage="$(mktemp -d "${BUILD_ROOT}/.qp-patch-stage-XXXXXX")"
                    trap 'rm -rf -- "$stage"' EXIT
                    git -C "${src_dir}" archive HEAD | tar -x -C "${stage}"
                    (cd "${stage}" && git apply --check "${patch_file}" >/dev/null 2>&1)
                ); then
                    echo "[qp-qemu-stack] Refreshing cached tree to upstream HEAD and applying: ${label}"
                    git -C "${src_dir}" checkout -- .
                    (cd "${src_dir}" && git apply "${patch_file}")
                    cp "${patch_file}" "${applied_copy}" 2>/dev/null || true
                    return 0
                fi
            fi
            ;;
    esac

    echo "[qp-qemu-stack] Patch does not apply cleanly (neither forward nor reverse): ${label}" >&2
    exit 1
}

mkdir -p "${PREFIX}/bin" "${PREFIX}/lib" "${BUILD_ROOT}"

fetch_and_extract "${VIRGL_TARBALL_URL}" "virglrenderer-${VIRGL_VER}.tar.gz" "${VIRGL_SRC}"
fetch_and_extract "${QEMU_TARBALL_URL}" "qemu-${QEMU_VER}.tar.xz" "${QEMU_SRC}"

apply_patch_idempotent "${VIRGL_SRC}" "${VIRGL_PATCH}" "virglrenderer-${VIRGL_VER}-qemuplay.patch"
apply_patch_idempotent "${QEMU_SRC}" "${QEMU_PATCH}" "qemu-${QEMU_VER}-qemuplay.patch"

QEMUPLAY_MARCH="${QEMUPLAY_MARCH:-native}"

echo "[qp-qemu-stack] Building virglrenderer ${VIRGL_VER} (march=${QEMUPLAY_MARCH}, worker=thread)..."
rm -rf "${VIRGL_SRC}/build"
meson setup "${VIRGL_SRC}/build" "${VIRGL_SRC}" \
    -Dbuildtype=release \
    -Dprefix="${PREFIX}" \
    -Dlibdir=lib \
    -Db_ndebug=true \
    -Db_lto=true \
    -Dcheck-gl-errors=false \
    -Drender-server-worker=thread \
    -Dc_args="-O3 -march=${QEMUPLAY_MARCH}" \
    -Dplatforms=egl \
    -Dvenus=true \
    -Dtests=false
ninja -C "${VIRGL_SRC}/build" -j"$(nproc)"
ninja -C "${VIRGL_SRC}/build" install
for so_file in "${PREFIX}"/lib/libvirglrenderer.so.*.*.*; do
    [ -f "${so_file}" ] && strip --strip-unneeded "${so_file}"
done
if [ -f "${PREFIX}/libexec/virgl_render_server" ]; then
    strip --strip-unneeded "${PREFIX}/libexec/virgl_render_server"
fi

RUTABAGA_FLAGS=()
if pkg-config --exists rutabaga_gfx_ffi; then
    RUTABAGA_FLAGS+=(--enable-rutabaga-gfx)
fi

echo "[qp-qemu-stack] Building QEMU ${QEMU_VER} (march=${QEMUPLAY_MARCH})..."
rm -rf "${QEMU_SRC}/build"
mkdir -p "${QEMU_SRC}/build"
(
    cd "${QEMU_SRC}/build"
    PKG_CONFIG_PATH="${PREFIX}/lib/pkgconfig${PKG_CONFIG_PATH:+:${PKG_CONFIG_PATH}}" \
    ../configure \
        --prefix="${PREFIX}" \
        --target-list=x86_64-softmmu \
        --enable-kvm --disable-tcg --disable-mshv --disable-nitro --disable-xen \
        --disable-debug-info --disable-qom-cast-debug --disable-stack-protector --disable-werror \
        --enable-trace-backends=nop \
        --enable-lto \
        --extra-cflags="-O3 -march=${QEMUPLAY_MARCH} -fzero-call-used-regs=skip -ftrivial-auto-var-init=uninitialized -DG_DISABLE_CAST_CHECKS" \
        --extra-ldflags="-Wl,-rpath,\$ORIGIN/../lib/qemuplay:\$ORIGIN/../lib:${PREFIX}/lib" \
        --enable-dbus-display --enable-opengl --enable-virglrenderer \
        "${RUTABAGA_FLAGS[@]}" \
        --enable-linux-io-uring --enable-slirp --enable-passt \
        --enable-pipewire --enable-pa \
        --disable-alsa --disable-jack --disable-sndio --disable-oss \
        --disable-rdma --disable-af-xdp --disable-bpf --disable-vde \
        --disable-curl --disable-libssh --disable-fuse --disable-libdaxctl \
        --disable-auth-pam --disable-libdw --disable-libcbor --disable-smartcard \
        --disable-usb-redir --disable-gtk --disable-sdl --disable-vnc --disable-spice \
        --audio-drv-list=pipewire,pa \
        --disable-docs --disable-guest-agent --disable-tools
    ninja -j"$(nproc)" qemu-system-x86_64
    install -m 0755 qemu-system-x86_64 "${PREFIX}/bin/qemuplay-qemu"
)
strip --strip-unneeded "${PREFIX}/bin/qemuplay-qemu"

echo "[qp-qemu-stack] Installed:"
ls -lh "${PREFIX}/bin/qemuplay-qemu" "${PREFIX}/lib/libvirglrenderer.so.1.11.0"
