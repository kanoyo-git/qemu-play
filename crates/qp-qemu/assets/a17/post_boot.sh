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
settings put global window_animation_scale 0 >/dev/null 2>&1 || true
settings put global transition_animation_scale 0 >/dev/null 2>&1 || true
settings put global animator_duration_scale 0 >/dev/null 2>&1 || true
settings put global cached_apps_freezer enabled >/dev/null 2>&1 || true
settings put secure immersive_mode_confirmations confirmed >/dev/null 2>&1 || true
dumpsys deviceidle disable >/dev/null 2>&1 || true
cmd power set-fixed-performance-mode-enabled true >/dev/null 2>&1 || true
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

echo fq > /proc/sys/net/core/default_qdisc 2>/dev/null || true
echo bbr > /proc/sys/net/ipv4/tcp_congestion_control 2>/dev/null || true
echo 0 > /proc/sys/vm/compaction_proactiveness 2>/dev/null || true
echo 50 > /proc/sys/vm/vfs_cache_pressure 2>/dev/null || true
echo 5 > /proc/sys/vm/dirty_background_ratio 2>/dev/null || true
echo 15 > /proc/sys/vm/dirty_ratio 2>/dev/null || true
echo 20 > /proc/sys/vm/swappiness 2>/dev/null || true
echo 0 > /proc/sys/vm/page-cluster 2>/dev/null || true
if [ -b /dev/block/zram0 ] && ! grep -q '/dev/block/zram0' /proc/swaps 2>/dev/null; then
	_z_real_kb=$(awk '/^MemTotal:/{print $2; exit}' /dev/.qp_realproc/meminfo 2>/dev/null)
	[ -n "$_z_real_kb" ] || _z_real_kb=$(awk '/^MemTotal:/{print $2; exit}' /proc/meminfo 2>/dev/null)
	case "$_z_real_kb" in ''|*[!0-9]*) _z_real_kb=0 ;; esac
	if [ "$_z_real_kb" -gt 0 ]; then
		_z_kb=$((_z_real_kb / 4))
		[ "$_z_kb" -lt 524288 ] && _z_kb=524288
		[ "$_z_kb" -gt 2097152 ] && _z_kb=2097152
		_z_bytes=$((_z_kb * 1024))
		echo lz4 > /sys/block/zram0/comp_algorithm 2>/dev/null || true
		if echo "$_z_bytes" > /sys/block/zram0/disksize 2>/dev/null; then
			mkswap /dev/block/zram0 >/dev/null 2>&1 || true
			swapon /dev/block/zram0 -p 100 >/dev/null 2>&1 || true
		fi
	fi
fi
if [ -w /dev/cpuctl/top-app/cpu.uclamp.min ]; then
	echo 20 > /dev/cpuctl/top-app/cpu.uclamp.min 2>/dev/null || true
fi
if [ -w /dev/cpuctl/top-app/cpu.shares ]; then
	echo 2048 > /dev/cpuctl/top-app/cpu.shares 2>/dev/null || true
fi
if [ -w /dev/cpuctl/background/cpu.uclamp.max ]; then
	echo 30 > /dev/cpuctl/background/cpu.uclamp.max 2>/dev/null || true
fi
if [ -w /dev/cpuctl/background/cpu.shares ]; then
	echo 128 > /dev/cpuctl/background/cpu.shares 2>/dev/null || true
fi
_ncpu=$(nproc 2>/dev/null || echo 4)
case "$_ncpu" in ''|*[!0-9]*) _ncpu=4 ;; esac
if [ "$_ncpu" -ge 4 ]; then
	_last=$((_ncpu - 1))
	_bg_start=$((_ncpu - 2))
	if [ -w /dev/cpuset/background/cpus ]; then
		echo "0-${_last}" > /dev/cpuset/top-app/cpus 2>/dev/null || true
		echo "${_bg_start}-${_last}" > /dev/cpuset/background/cpus 2>/dev/null || true
		echo "${_bg_start}-${_last}" > /dev/cpuset/system-background/cpus 2>/dev/null || true
		echo "${_bg_start}-${_last}" > /dev/cpuset/restricted/cpus 2>/dev/null || true
	fi
	for _vdrv in virtio_input virtio_gpu virtio_snd; do
		for _vdev in /sys/bus/virtio/drivers/"$_vdrv"/virtio*; do
			[ -d "$_vdev" ] || continue
			_vname="${_vdev##*/}"
			for _irqf in "$_vdev"/../msi_irqs/*; do
				[ -e "$_irqf" ] || continue
				_irq="${_irqf##*/}"
				echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
			done
			if [ -r "$_vdev/../irq" ]; then
				_irq=$(cat "$_vdev/../irq" 2>/dev/null || true)
				case "$_irq" in ''|0|*[!0-9]*) ;; *)
					echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
				;; esac
			fi
			awk -v pat="${_vname}" '$0 ~ pat { sub(/:$/, "", $1); if ($1 ~ /^[0-9]+$/) print $1 }' /proc/interrupts 2>/dev/null | while IFS= read -r _irq; do
				echo 3 > "/proc/irq/${_irq}/smp_affinity" 2>/dev/null || true
			done
		done
	done
fi
for _q in /sys/block/vd*/queue /sys/block/loop*/queue; do
	[ -d "$_q" ] || continue
	echo none > "$_q/scheduler" 2>/dev/null || true
	echo 2 > "$_q/rq_affinity" 2>/dev/null || true
	echo 0 > "$_q/add_random" 2>/dev/null || true
	echo 0 > "$_q/iostats" 2>/dev/null || true
	echo 128 > "$_q/read_ahead_kb" 2>/dev/null || true
done
if ! grep -q 'QP_DEV_ADB=1' "$REAL_CMD"; then
    found=""
    for path in /system/bin/su /system/xbin/su /system_ext/bin/adb_root /data/adb /data/adbroot; do
        [ ! -e "$path" ] || found="$found $path"
    done
    echo "QP_ROOT_PATHS ${found:-none}" > /dev/ttyS0
fi
echo "QP_POST_BOOT fps=$TARGET_FPS mode=${MATCH_W}x${VID_H}@$MATCH_FPS sdk=$(getprop ro.build.version.sdk) release=$(getprop ro.build.version.release) tags=$(getprop ro.build.tags) debug=$(getprop ro.debuggable) adb=$(getprop init.svc.adbd) abi=$(getprop ro.product.cpu.abilist)" > /dev/ttyS0
