#!/usr/bin/env bash
set -euo pipefail

# QemuPlay Linux installer (AppImage + desktop menu integration + KVM check)
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/kanoyo-git/qemu-play/main/scripts/install.sh | bash

REPO="kanoyo-git/qemu-play"
VERSION="${QEMUPLAY_VERSION:-latest}"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/applications"
ICON_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/icons/hicolor"
INSTALL_PATH="${BIN_DIR}/QemuPlay.AppImage"
SYMLINK_PATH="${BIN_DIR}/qemuplay"

for tool in curl sha256sum; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "Ошибка: требуется утилита '${tool}'." >&2
        exit 1
    fi
done

ARCH="$(uname -m)"
if [ "${ARCH}" != "x86_64" ]; then
    echo "Ошибка: QemuPlay поддерживает только x86_64 (обнаружено: ${ARCH})." >&2
    exit 1
fi

if [ "${VERSION}" = "latest" ]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

APPIMAGE_URL="${BASE_URL}/QemuPlay-x86_64.AppImage"
SHA_URL="${BASE_URL}/QemuPlay-x86_64.AppImage.sha256"

mkdir -p "${BIN_DIR}" "${APP_DIR}" "${ICON_DIR}/scalable/apps" "${ICON_DIR}/256x256/apps"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

echo "Скачивание QemuPlay (${VERSION})..."
curl -fL --progress-bar --retry 3 -o "${TMP_DIR}/QemuPlay-x86_64.AppImage" "${APPIMAGE_URL}"

if curl -fsSL --retry 2 -o "${TMP_DIR}/QemuPlay-x86_64.AppImage.sha256" "${SHA_URL}"; then
    echo "Проверка SHA-256..."
    (cd "${TMP_DIR}" && sha256sum -c QemuPlay-x86_64.AppImage.sha256)
fi

install -m 0755 "${TMP_DIR}/QemuPlay-x86_64.AppImage" "${INSTALL_PATH}"
ln -sf "${INSTALL_PATH}" "${SYMLINK_PATH}"

# Extract icon from the AppImage for the system application menu.
if (cd "${TMP_DIR}" && "${INSTALL_PATH}" --appimage-extract usr/share/icons/hicolor/scalable/apps/qemuplay.svg >/dev/null 2>&1); then
    cp -f "${TMP_DIR}/squashfs-root/usr/share/icons/hicolor/scalable/apps/qemuplay.svg" "${ICON_DIR}/scalable/apps/qemuplay.svg"
fi
if (cd "${TMP_DIR}" && "${INSTALL_PATH}" --appimage-extract qemuplay.png >/dev/null 2>&1); then
    cp -f "${TMP_DIR}/squashfs-root/qemuplay.png" "${ICON_DIR}/256x256/apps/qemuplay.png"
fi

cat > "${APP_DIR}/qemuplay.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Version=1.0
Name=QemuPlay
GenericName=Android Gaming Emulator
Comment=High-FPS KVM Android Emulator for Linux
Exec="${INSTALL_PATH}" %U
Icon=qemuplay
Terminal=false
Categories=Game;Emulator;
Keywords=android;emulator;gaming;kvm;qemu;
StartupWMClass=io.github.qemuplay.QemuPlay
DESKTOP

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${APP_DIR}" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${ICON_DIR}" >/dev/null 2>&1 || true
fi

echo ""
echo "QemuPlay установлен: ${INSTALL_PATH}"
echo "Ярлык добавлен в меню приложений."

if [ ! -e /dev/kvm ]; then
    echo "Внимание: /dev/kvm не найден — включите виртуализацию (VT-x / AMD-V) в BIOS."
elif [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
    echo "Внимание: нет прав на /dev/kvm. Выполните один раз и перезайдите в сессию:"
    echo "  sudo usermod -aG kvm \"\$USER\""
fi

echo ""
echo "Запуск: ${SYMLINK_PATH}"
