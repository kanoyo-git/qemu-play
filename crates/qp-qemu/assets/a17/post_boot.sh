#!/system/bin/sh
REAL_CMD="/dev/.qp_realproc/cmdline"
[ -r "$REAL_CMD" ] || REAL_CMD="/proc/cmdline"
if ! grep -q "QP_DEV_ADB=1" "$REAL_CMD" 2>/dev/null; then
	settings put global adb_enabled 0 >/dev/null 2>&1 || true
	settings put global adb_wifi_enabled 0 >/dev/null 2>&1 || true
	settings put global development_settings_enabled 0 >/dev/null 2>&1 || true
	stop adbd
fi
settings put global device_name "$(getprop ro.product.model)"
setprop persist.sys.timezone "$(getprop ro.qp.timezone)"
[ -n "$(getprop persist.sys.locale)" ] || setprop persist.sys.locale "$(getprop ro.product.locale)" >/dev/null 2>&1 || true
# No setup wizard is installed to mark the session ready. Settings exits without these.
settings put secure user_setup_complete 1
settings put global device_provisioned 1
settings put global stay_on_while_plugged_in 7 >/dev/null 2>&1 || true
settings put system screen_off_timeout 2147483647 >/dev/null 2>&1 || true
dumpsys deviceidle disable >/dev/null 2>&1 || true
svc power stayon true >/dev/null 2>&1 || true
locksettings set-disabled true >/dev/null 2>&1 || true
settings put secure lockscreen.disabled 1 >/dev/null 2>&1 || true
wm dismiss-keyguard >/dev/null 2>&1 || true
pm uninstall --user 0 me.weishu.kernelsu >/dev/null 2>&1 || true
pm disable-user --user 0 org.blissroms.about.bliss >/dev/null 2>&1 || true
pm disable-user --user 0 org.blissroms.updater >/dev/null 2>&1 || true
pm disable-user --user 0 org.blissroms.setupwizard >/dev/null 2>&1 || true
TARGET_FPS=240
VID_W=1600
VID_H=900
CMDLINE_RAW=$(cat "$REAL_CMD" 2>/dev/null || true)
for tok in $CMDLINE_RAW; do
	case "$tok" in
		QP_TARGET_FPS=*)
			val="${tok#QP_TARGET_FPS=}"
			case "$val" in ''|*[!0-9]*) ;; *) TARGET_FPS="$val" ;; esac
			;;
		video=Virtual-1:*)
			spec="${tok#video=Virtual-1:}"
			spec="${spec%%@*}"
			spec="${spec%%MR*}"
			spec="${spec%%M*}"
			spec="${spec%%R*}"
			VID_W="${spec%x*}"
			VID_H="${spec#*x}"
			;;
	esac
done
case "$VID_W" in ''|*[!0-9]*) VID_W=1600 ;; esac
case "$VID_H" in ''|*[!0-9]*) VID_H=900 ;; esac
VID_W_ALIGNED=$((VID_W - (VID_W % 8)))

MATCH_W="$VID_W"
MATCH_FPS=""
MATCH_PAIR=$(dumpsys display | grep -oE "width=($VID_W|$VID_W_ALIGNED), height=$VID_H, (fps|vsyncRate)=[0-9.]+" \
    | awk -F '[=,]' -v target="$TARGET_FPS" '
        { d=$6-target; if (d<0) d=-d; if (!best || d<delta) { best=$6; width=$2; delta=d } }
        END { if (best) print width, best }')
if [ -n "$MATCH_PAIR" ]; then
	MATCH_W="${MATCH_PAIR%% *}"
	MATCH_FPS="${MATCH_PAIR#* }"
fi
[ -n "$MATCH_FPS" ] || MATCH_FPS="${TARGET_FPS}.0"
USER_RR="$MATCH_FPS"
MIN_RR=$(awk -v f="$MATCH_FPS" 'BEGIN { m = int(f) - 2; if (m < 1) m = 1; printf "%.1f", m }')
PEAK_RR=$(awk -v f="$MATCH_FPS" 'BEGIN { printf "%.1f", int(f) + 5 }')
setprop persist.graphics.game_default_frame_rate.disabled true >/dev/null 2>&1 || true
settings put system min_refresh_rate "$MIN_RR" >/dev/null 2>&1 || true
settings put system peak_refresh_rate "$PEAK_RR" >/dev/null 2>&1 || true
settings put system user_refresh_rate "$USER_RR" >/dev/null 2>&1 || true
cmd display set-match-content-frame-rate-pref 0 >/dev/null 2>&1 || true
cmd display set-user-preferred-display-mode "$MATCH_W" "$VID_H" "$MATCH_FPS" >/dev/null 2>&1 || true

dumpsys battery set ac 1 >/dev/null 2>&1 || true
dumpsys battery set usb 0 >/dev/null 2>&1 || true
dumpsys battery set wireless 0 >/dev/null 2>&1 || true
dumpsys battery set level 85 >/dev/null 2>&1 || true
dumpsys battery set status 2 >/dev/null 2>&1 || true
dumpsys battery set health 2 >/dev/null 2>&1 || true
dumpsys battery set temp 310 >/dev/null 2>&1 || true
dumpsys battery set present 1 >/dev/null 2>&1 || true
if ! grep -q 'QP_DEV_ADB=1' "$REAL_CMD"; then
    found=""
    for path in /system/bin/su /system/xbin/su /system_ext/bin/adb_root /data/adb /data/adbroot; do
        [ ! -e "$path" ] || found="$found $path"
    done
    echo "QP_ROOT_PATHS ${found:-none}" > /dev/ttyS0
fi
echo "QP_POST_BOOT fps=$TARGET_FPS mode=${MATCH_W}x${VID_H}@$MATCH_FPS sdk=$(getprop ro.build.version.sdk) release=$(getprop ro.build.version.release) tags=$(getprop ro.build.tags) debug=$(getprop ro.debuggable) adb=$(getprop init.svc.adbd) abi=$(getprop ro.product.cpu.abilist)" > /dev/ttyS0
