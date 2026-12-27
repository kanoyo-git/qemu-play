#!/usr/bin/env bash
set -euo pipefail

# Packages ready-to-boot Android 13 and/or Android 17 runtime images from ~/.cache/qemuplay
# into compressed .zst archives + SHA-256 verified manifest JSONs for fast cold provisioning
# (local offline prebuilt/ directory or GitHub Releases `images-v1`).
#
# Usage:
#   scripts/pack_prebuilt_images.sh [a13|a17|all] [output_dir]

TARGET="${1:-all}"
OUT_BASE="${2:-${PWD}/dist/prebuilt}"
CACHE_DIR="${XDG_CACHE_HOME:-${HOME}/.cache}/qemuplay"
RUNTIME_DIR="${CACHE_DIR}/runtime"
KERNELS_DIR="${CACHE_DIR}/kernels"
ZSTD_LEVEL="${ZSTD_LEVEL:-9}"

command -v zstd >/dev/null || { echo "Missing required tool: zstd" >&2; exit 1; }
command -v sha256sum >/dev/null || { echo "Missing required tool: sha256sum" >&2; exit 1; }
command -v python3 >/dev/null || { echo "Missing required tool: python3" >&2; exit 1; }

A13_SCHEMA="$(sed -n 's/^pub const INITRD_SCHEMA_VERSION: u32 = \([0-9][0-9]*\);/\1/p' crates/qp-qemu/src/provision.rs | head -n 1)"
A17_SCHEMA="$(sed -n 's/^pub const INITRD_A17_SCHEMA_VERSION: u32 = \([0-9][0-9]*\);/\1/p' crates/qp-qemu/src/provision/a17.rs | head -n 1)"

if [ -z "${A13_SCHEMA}" ] || [ -z "${A17_SCHEMA}" ]; then
    echo "Failed to read initrd schema versions from crates/qp-qemu/src/provision*.rs" >&2
    exit 1
fi

pack_file() {
    local role="$1"
    local src="$2"
    local fname="$3"
    local mode="$4"
    local out_dir="$5"
    local meta_file="$6"

    if [ ! -f "${src}" ]; then
        echo "Missing required runtime image: ${src}" >&2
        exit 1
    fi
    local uncomp_bytes uncomp_sha comp_path url comp_bytes comp_sha
    uncomp_bytes="$(stat -c%s "${src}")"
    uncomp_sha="$(sha256sum "${src}" | awk '{print $1}')"

    if [ "${mode}" = "zstd" ]; then
        url="${fname}.zst"
        comp_path="${out_dir}/${url}"
        echo "  [zstd -${ZSTD_LEVEL}] ${fname} -> ${url}"
        zstd "-${ZSTD_LEVEL}" -T0 -f -q -o "${comp_path}" "${src}"
    else
        url="${fname}"
        comp_path="${out_dir}/${url}"
        echo "  [copy] ${fname}"
        cp -f "${src}" "${comp_path}"
    fi
    comp_bytes="$(stat -c%s "${comp_path}")"
    comp_sha="$(sha256sum "${comp_path}" | awk '{print $1}')"

    local parts_csv=""
    # Split archives over 1.9 GiB into 1.5 GiB parts so every asset fits GitHub Releases' 2 GiB cap.
    if [ "${comp_bytes}" -gt 1900000000 ]; then
        rm -f "${comp_path}".part*
        split -b 1500M -d -a 2 "${comp_path}" "${comp_path}.part"
        rm -f "${comp_path}"
        for part in "${comp_path}".part*; do
            local pbase
            pbase="$(basename "${part}")"
            if [ -z "${parts_csv}" ]; then
                parts_csv="${pbase}"
            else
                parts_csv="${parts_csv},${pbase}"
            fi
        done
        echo "  [split] ${url} -> ${parts_csv}"
    fi

    printf '%s|%s|%s|%s|%s|%s|%s|%s|%s\n' \
        "${role}" "${fname}" "${url}" "${mode}" \
        "${comp_bytes}" "${comp_sha}" "${uncomp_bytes}" "${uncomp_sha}" "${parts_csv}" >> "${meta_file}"
}

write_manifest() {
    local api_level="$1"
    local initrd_schema="$2"
    local meta_file="$3"
    local manifest_out="$4"

    python3 - "${api_level}" "${initrd_schema}" "${meta_file}" "${manifest_out}" <<'PY'
import json, sys

api_level = int(sys.argv[1])
initrd_schema = int(sys.argv[2])
meta_path = sys.argv[3]
out_path = sys.argv[4]

files = []
with open(meta_path, "r", encoding="utf-8") as f:
    for line in f:
        line = line.strip()
        if not line:
            continue
        role, fname, url, comp, cbytes, csha, ubytes, usha, parts_csv = line.split("|")
        entry = {
            "role": role,
            "filename": fname,
            "url": url,
            "compression": comp,
            "compressed_bytes": int(cbytes),
            "compressed_sha256": csha,
            "uncompressed_bytes": int(ubytes),
            "uncompressed_sha256": usha,
        }
        if parts_csv:
            entry["parts"] = parts_csv.split(",")
        files.append(entry)

manifest = {
    "schema_version": 1,
    "api_level": api_level,
    "initrd_schema_version": initrd_schema,
    "files": files,
}
with open(out_path, "w", encoding="utf-8") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
PY
}

pack_a13() {
    local out_dir="${OUT_BASE}/api33"
    mkdir -p "${out_dir}"
    local meta
    meta="$(mktemp)"
    trap 'rm -f "${meta}"' RETURN

    local kernel_src kernel_name
    if [ -f "${KERNELS_DIR}/qemuplay-6.1-bzImage" ]; then
        kernel_src="${KERNELS_DIR}/qemuplay-6.1-bzImage"
        kernel_name="qemuplay-6.1-bzImage"
    else
        kernel_src="${KERNELS_DIR}/gki-android14-6.1-17289402-bzImage"
        kernel_name="gki-android14-6.1-17289402-bzImage"
    fi

    echo "Packaging Android 13 prebuilt bundle (initrd schema v${A13_SCHEMA}) -> ${out_dir}"
    pack_file "system" "${RUNTIME_DIR}/system.efs" "system.efs" "zstd" "${out_dir}" "${meta}"
    pack_file "initrd" "${RUNTIME_DIR}/initrd-gki61.img" "initrd-gki61.img" "none" "${out_dir}" "${meta}"
    pack_file "bridge" "${RUNTIME_DIR}/teto-overlay.img" "teto-overlay.img" "zstd" "${out_dir}" "${meta}"
    pack_file "kernel" "${kernel_src}" "${kernel_name}" "none" "${out_dir}" "${meta}"

    write_manifest 33 "${A13_SCHEMA}" "${meta}" "${out_dir}/manifest-a13.json"
    echo "Done: ${out_dir}/manifest-a13.json"
    du -sh "${out_dir}"
}

pack_a17() {
    local out_dir="${OUT_BASE}/api37"
    mkdir -p "${out_dir}"
    local meta
    meta="$(mktemp)"
    trap 'rm -f "${meta}"' RETURN

    local kernel_src kernel_name
    if [ -f "${KERNELS_DIR}/qemuplay-6.12-bzImage" ]; then
        kernel_src="${KERNELS_DIR}/qemuplay-6.12-bzImage"
        kernel_name="qemuplay-6.12-bzImage"
    else
        kernel_src="${KERNELS_DIR}/gki-android16-6.12-17292244-bzImage"
        kernel_name="gki-android16-6.12-17292244-bzImage"
    fi

    echo "Packaging Android 17 prebuilt bundle (initrd schema v${A17_SCHEMA}) -> ${out_dir}"
    pack_file "system" "${RUNTIME_DIR}/system_a17.efs" "system_a17.efs" "zstd" "${out_dir}" "${meta}"
    pack_file "initrd" "${RUNTIME_DIR}/initrd-a17-gki612.img" "initrd-a17-gki612.img" "none" "${out_dir}" "${meta}"
    pack_file "bridge" "${RUNTIME_DIR}/a17-dual-bridge.img" "a17-dual-bridge.img" "zstd" "${out_dir}" "${meta}"
    pack_file "gapps" "${RUNTIME_DIR}/a17-gapps.img" "a17-gapps.img" "zstd" "${out_dir}" "${meta}"
    pack_file "kernel" "${kernel_src}" "${kernel_name}" "none" "${out_dir}" "${meta}"

    write_manifest 37 "${A17_SCHEMA}" "${meta}" "${out_dir}/manifest-a17.json"
    echo "Done: ${out_dir}/manifest-a17.json"
    du -sh "${out_dir}"
}

case "${TARGET}" in
    a13) pack_a13 ;;
    a17) pack_a17 ;;
    all) pack_a13; pack_a17 ;;
    *)
        echo "Usage: $0 [a13|a17|all] [output_dir]" >&2
        exit 1
        ;;
esac
