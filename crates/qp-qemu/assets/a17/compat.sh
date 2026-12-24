#!/system/bin/sh
# Only the first boot of a legacy disk needs a framework restart. Remove the
# transient SystemConfig override only once PackageManager has saved its state.
bt_saved() {
    # PackageManager writes asynchronously. Verify the persisted record before
    # restarting, without modifying its binary XML or unrelated user settings.
    for i in 1 2 3 4 5 6 7 8 9 10; do
        record=$(abx2xml /data/system/users/0/package-restrictions.xml - |
            grep -F '<pkg name="com.android.bluetooth"')
        case "$record" in
            ''|*' enabled="'*) sleep 1 ;;
            *) return 0 ;;
        esac
    done
    return 1
}
bt_override=/system/etc/permissions/qp_bt_migration.xml
bt_ready=/data/system/qp_vhci_ready
if [ ! -e "$bt_ready" ] && [ -d /sys/class/bluetooth/hci0 ]; then
    if [ -f "$bt_override" ]; then
        if pm default-state --user 0 com.android.bluetooth &&
            pm list packages -e --user 0 com.android.bluetooth | grep -qx 'package:com.android.bluetooth' &&
            bt_saved && rm "$bt_override"; then
            echo "QP_BT_MIGRATION restarting framework" > /dev/ttyS0
            setprop sys.boot_completed 0
            setprop ctl.restart zygote
            exit 0
        fi
        echo "QP_BT_MIGRATION failed" > /dev/ttyS0
    elif pm has-feature android.hardware.bluetooth; then
        touch "$bt_ready"
        echo "QP_BT_READY" > /dev/ttyS0
    fi
fi

# ANGLE on Venus can block HCR2's GL thread in eglCreateWindowSurface.
# Use the platform Mesa driver for this package only. Android pairs these
# comma-separated lists by index. Preserve existing per-app choices.
configure_hcr2() {
    pkg=com.fingersoft.hcr2
    pkgs=$(settings get global angle_gl_driver_selection_pkgs) || return 1
    values=$(settings get global angle_gl_driver_selection_values) || return 1
    [ "$pkgs" != null ] || pkgs=
    [ "$values" != null ] || values=
    case ",$pkgs," in
        *",$pkg,"*) return 0 ;;
    esac
    [ "$(printf '%s\n' "$pkgs" | awk -F, '{print NF}')" = \
      "$(printf '%s\n' "$values" | awk -F, '{print NF}')" ] || return 1
    settings put global angle_gl_driver_selection_pkgs "${pkgs:+$pkgs,}$pkg" || return 1
    if ! settings put global angle_gl_driver_selection_values "${values:+$values,}native"; then
        if [ -n "$pkgs" ]; then
            settings put global angle_gl_driver_selection_pkgs "$pkgs"
        else
            settings delete global angle_gl_driver_selection_pkgs
        fi
        return 1
    fi
}
configure_hcr2 || echo "QP_HCR2 could not set native EGL" > /dev/ttyS0
setprop sys.qp.compat_ready 1
