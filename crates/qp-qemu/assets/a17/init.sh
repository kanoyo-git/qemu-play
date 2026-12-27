# The outer EROFS holds the Android system.img filesystem. BlissOS's
# overlay_remounter requires the system root to stay a plain read-only mount.
qp_fail() {
    echo "[qp-a17] FAILED: $*" >/dev/ttyS0
    busybox poweroff -f
    exit 1
}

qp_disk() {
    for i in $(seq 1 50); do
        [ -b "$1" ] && return
        busybox mdev -s
        sleep 0.1
    done
    qp_fail "missing disk $1"
}

# APK trees are mounted in place. Copying an APK to the 128 MiB scratch
# filesystem would exhaust it before system_server could start.
qp_bind_entry() {
    if [ -d "$1" ] && [ ! -L "$1" ]; then
        mkdir -p "$2"
        mount --bind "$1" "$2" || qp_fail "bind $1"
    else
        cp -a "$1" "$2" || qp_fail "copy $1"
    fi
}

qp_merge_partition() {
    base=/android/system/$1
    extra=/qp_gapps/system/$1
    dst=/dev/.qp_g/$1
    mkdir -p "$dst"
    for src in "$base"/* "$extra"/*; do
        [ -e "$src" ] || [ -L "$src" ] || continue
        name=${src##*/}
        [ -e "$dst/$name" ] || [ -L "$dst/$name" ] || case "$name" in
            app|priv-app|overlay)
                mkdir -p "$dst/$name"
                for child in "$extra/$name"/* "$base/$name"/*; do
                    [ -e "$child" ] || [ -L "$child" ] || continue
                    target="$dst/$name/${child##*/}"
                    [ -e "$target" ] || [ -L "$target" ] || qp_bind_entry "$child" "$target"
                done
                ;;
            etc|framework|lib|lib64)
                mkdir -p "$dst/$name"
                for tree in "$base/$name" "$extra/$name"; do
                    [ -d "$tree" ] || continue
                    cp -a "$tree/." "$dst/$name/" || qp_fail "merge $tree"
                done
                ;;
            *) qp_bind_entry "$src" "$dst/$name" ;;
        esac
    done
    mount -o rbind "$dst" "$base" || qp_fail "rbind $base"
}

if grep -q 'QP_RAW_SYSTEM=1' /proc/cmdline; then
    qp_disk /dev/vda
    qp_disk /dev/vdb
    qp_disk /dev/vdc
    mkdir -p /sfs /android /mnt /qp_ov /dev/.qp_s /dev/block/by-name
    [ -b /dev/loop0 ] || mknod -m 660 /dev/loop0 b 7 0
    mount -t erofs -o ro /dev/vdb /sfs || qp_fail system.efs
    if (losetup --direct-io=on /dev/loop0 /sfs/system.img 2>/dev/null && mount -o ro /dev/loop0 /android 2>/dev/null); then
        :
    else
        losetup -d /dev/loop0 2>/dev/null || true
        mount -o loop,ro /sfs/system.img /android || qp_fail system.img
    fi
    export MODE_BASE=/android SRC=
    ln -sf android/system android/vendor /
    ln -sf /vendor/firmware /system/lib/modules /lib
    mkdir -p /lib/modules
    ln -sf /system/lib/modules /lib/modules/"$(uname -r)"
    ln -sf /dev/vda /dev/block/by-name/userdata
    for s in /scripts/*; do [ -f "$s" ] && . "$s"; done
    echo "none /cache tmpfs nosuid,nodev,noatime defaults" > /tmp/fstab.real
    for f in /android/fstab.*; do
        [ -f "$f" ] || continue
        busybox awk '!($2=="/data" && $3=="auto") && $1!="/dev/block/by-name/userdata"' "$f" >> /tmp/fstab.real
    done
    for f in /android/fstab.bliss_x86_64_tablet /android/fstab.android_x86_64; do
        [ -f "$f" ] || continue
        mount --bind /tmp/fstab.real "$f" || qp_fail "$f"
    done
    mount -t ext4 -o ro /dev/vdc /qp_ov || qp_fail bridge
    mount -t tmpfs -o size=768M,mode=0755 tmpfs /dev/.qp_s || qp_fail tmpfs
    for sub in lib64 bin etc; do
        mkdir -p "/dev/.qp_s/$sub"
        cp -a "/android/system/$sub/." "/dev/.qp_s/$sub/" || qp_fail "$sub"
        cp -a "/qp_ov/system/$sub/." "/dev/.qp_s/$sub/" || qp_fail "bridge $sub"
        mount --bind "/dev/.qp_s/$sub" "/android/system/$sub" || qp_fail "bind $sub"
    done
    if grep -q 'QP_GAPPS=1' /proc/cmdline; then
        qp_disk /dev/vdd
        mkdir -p /qp_gapps /dev/.qp_g
        mount -t ext4 -o ro /dev/vdd /qp_gapps || qp_fail GApps
        mount -t tmpfs -o size=128M,mode=0755 tmpfs /dev/.qp_g || qp_fail tmpfs
        qp_merge_partition product
        qp_merge_partition system_ext
        if [ -d /qp_gapps/system/etc ]; then
            cp -a /qp_gapps/system/etc/. /android/system/etc/ || qp_fail "GApps permissions"
        fi
    fi

    cd /android || qp_fail android
    bliss_feature
    . /gki-mods/profile.sh
    mkdir -p system/etc/berberis
    for f in system/etc/cpuinfo.arm64.txt system/etc/berberis/cpuinfo.arm64.txt; do
        cp /tmp/qp_cpuinfo.txt "$f" || qp_fail "$f"
        busybox chmod 0444 "$f"
    done
    # Keep Mesa as the actual ICD. The 64-bit HAL wrapper only changes reported
    # device properties. Bind the existing HALs instead of copying 119 MiB.
    hw=system/vendor/lib64/hw
    stage=/dev/.qp_s/.hw64
    mkdir -p "$stage"
    for src in "$hw"/*; do
        name=${src##*/}
        if [ -f "$src" ] && [ ! -L "$src" ]; then
            touch "$stage/$name"
            mount --bind "$src" "$stage/$name" || qp_fail "$name"
        else
            qp_bind_entry "$src" "$stage/$name"
        fi
    done
    cp "$hw/vulkan.virtio.so" "$stage/.vk_backend.so"
    cp /gki-mods/vulkan.adreno64.so "$stage/vulkan.adreno.so"
    cp /tmp/qp_gpu_profile.conf "$stage/.vk_profile.conf"
    mount -o rbind "$stage" "$hw" || qp_fail "Vulkan HAL"
    cp /gki-mods/QemuPlay*Overlay.apk system/product/overlay/ || qp_fail "product overlays"
    if [ -f /gki-mods/QemuPlayIME.apk ]; then
        if mkdir -p system/product/app/QemuPlayIME 2>/dev/null; then
            cp /gki-mods/QemuPlayIME.apk system/product/app/QemuPlayIME/QemuPlayIME.apk || qp_fail "QemuPlayIME"
            busybox chmod 0755 system/product/app/QemuPlayIME
            busybox chmod 0644 system/product/app/QemuPlayIME/QemuPlayIME.apk
        else
            ime_stage=/dev/.qp_s/.qp_product_app
            mkdir -p "$ime_stage/QemuPlayIME"
            for child in system/product/app/*; do
                [ -e "$child" ] || [ -L "$child" ] || continue
                qp_bind_entry "$child" "$ime_stage/${child##*/}"
            done
            cp /gki-mods/QemuPlayIME.apk "$ime_stage/QemuPlayIME/QemuPlayIME.apk" || qp_fail "QemuPlayIME"
            busybox chmod 0755 "$ime_stage/QemuPlayIME"
            busybox chmod 0644 "$ime_stage/QemuPlayIME/QemuPlayIME.apk"
            mount -o rbind "$ime_stage" system/product/app || qp_fail "QemuPlayIME rbind"
        fi
    fi
    . /gki-mods/props.sh

    # BlissOS permanently disables the system package if its one-shot
    # hciconfig probe races controller registration. That breaks the next boot.
    busybox sed -i '/hciconfig .*|| pm disable com.android.bluetooth$/d' system/etc/init.sh || qp_fail bluetooth
    cp /gki-mods/qp_vhci system/bin/qp_vhci || qp_fail vhci
    busybox chmod 0755 system/bin/qp_vhci
    cp /gki-mods/compat.rc system/etc/init/qp_compat.rc || qp_fail bluetooth
    for d in system/bin system/xbin system/system_ext/bin system/system_ext/xbin system/vendor/bin system/product/bin; do
        [ -d "$d" ] || continue
        for bin in su daemonsu busybox ksud magisk adb_root; do
            [ -e "$d/$bin" ] || [ -L "$d/$bin" ] || continue
            clean="/dev/.qp_s/.qp_clean_$(echo "$d" | busybox tr / _)"
            mkdir -p "$clean"
            cp -a "$d/." "$clean/" || qp_fail "$d"
            for b in su daemonsu busybox ksud magisk adb_root; do rm -f "$clean/$b"; done
            mount --bind "$clean" "$d" || qp_fail "$d"
            break
        done
    done
    : > /dev/.qp_s/empty.rc
    if [ -f system/system_ext/etc/init/adb_root.rc ]; then
        mount --bind /dev/.qp_s/empty.rc system/system_ext/etc/init/adb_root.rc || qp_fail adb_root
    fi
    busybox sed -i '/mkdir[[:space:]]\+\/data\/adb\([[:space:]]\|$\)/d' system/etc/init/hw/init.usb.rc || qp_fail usb
    busybox sed -i '/^[[:space:]]*start[[:space:]]\+console_ttyS0[[:space:]]*$/d' system/etc/init/hw/init.rc || qp_fail console

    hwc=hwcomposer.drm_minigbm.so
    mkdir -p /dev/.qp_s/.qp_hwc
    cp "system/vendor/lib64/hw/$hwc" "/dev/.qp_s/.qp_hwc/$hwc"
    /gki-mods/qp_binpatch 2>/dev/ttyS0 || qp_fail "BlissOS binary guards"
    mount --bind "/dev/.qp_s/.qp_hwc/$hwc" "system/vendor/lib64/hw/$hwc" || qp_fail hwc
    mount -t ext4 -o rw,noatime /dev/vda /android/data || qp_fail userdata
    # Older disks have com.android.bluetooth disabled. Let PackageManager
    # restore it before BluetoothComponent validates the service on startup.
    if [ -f data/system/users/0/package-restrictions.xml ] && [ ! -e data/system/qp_vhci_ready ]; then
        cat > system/etc/permissions/qp_bt_migration.xml <<'EOF' || qp_fail "Bluetooth migration"
<permissions>
    <unavailable-feature name="android.hardware.bluetooth" />
    <unavailable-feature name="android.hardware.bluetooth_le" />
</permissions>
EOF
    fi
    mkdir -p /android/data/local/tmp
    cp /tmp/qp_gpu_profile.conf /android/data/local/tmp/
    cp -a /gki-mods/rt system/etc/.qp_rt || qp_fail runtime
    busybox chmod 0700 system/etc/.qp_rt system/etc/.qp_rt/*
    cp /gki-mods/qp_boot.rc system/etc/init/qp_boot.rc
    if grep -q 'QP_DEV_ADB=1' /proc/cmdline; then
        printf '\non post-fs-data\n    setprop service.adb.tcp.port 5555\n    setprop persist.sys.usb.config adb\n    start adbd\n' >> system/etc/init/qp_boot.rc
    else
        cat /gki-mods/adb_off.rc >> system/etc/init/qp_boot.rc
    fi
    busybox chmod 0644 system/etc/init/qp_boot.rc
    for anim in system/media/bootanimation.zip system/product/media/bootanimation.zip; do
        [ -f "$anim" ] || continue
        cp /gki-mods/qp_bootanimation.zip /dev/.qp_s/bootanimation.zip
        mount --bind /dev/.qp_s/bootanimation.zip "$anim" || qp_fail bootanimation
    done
    . /gki-mods/wallpaper.sh
    echo >/proc/sys/kernel/hotplug
    echo /system/bin/modprobe >/proc/sys/kernel/modprobe
    export ANDROID_ROOT=/system
    echo "[qp-a17] switch_root /android" >/dev/ttyS0
    exec switch_root /android /init
fi
