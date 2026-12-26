# Sourced in the initramfs after the hardware profile has been resolved.
QP_DEX2OAT_THREADS=$(grep -c '^processor' /proc/cpuinfo 2>/dev/null || echo 4)
case "$QP_DEX2OAT_THREADS" in ''|*[!0-9]*) QP_DEX2OAT_THREADS=4 ;; esac
QP_DEX2OAT_THREADS=$((QP_DEX2OAT_THREADS - 1))
[ "$QP_DEX2OAT_THREADS" -lt 2 ] && QP_DEX2OAT_THREADS=2
[ "$QP_DEX2OAT_THREADS" -gt 6 ] && QP_DEX2OAT_THREADS=6
QP_REAL_RAM_KB=$(busybox awk '/^MemTotal:/{print $2; exit}' /proc/meminfo 2>/dev/null || echo 0)
case "$QP_REAL_RAM_KB" in ''|*[!0-9]*) QP_REAL_RAM_KB=0 ;; esac
if [ "$QP_REAL_RAM_KB" -ge 3670016 ]; then
    QP_HEAP_GROWTH="384m"
    QP_HEAP_SIZE="512m"
else
    QP_HEAP_GROWTH="256m"
    QP_HEAP_SIZE="512m"
fi

cat > /tmp/qp_device.prop <<PROPEOF
ro.hardware.hwcomposer=drm_minigbm
ro.hardware.gralloc=minigbm_gbm_mesa
ro.hardware.vulkan=adreno
ro.hardware.egl=mesa
ro.sf.lcd_density=$P_DPI
debug.ui.default_gralloc=4
debug.ui.default_mapper=4
ro.surface_flinger.max_frame_buffer_acquired_buffers=3
ro.surface_flinger.vsync_event_phase_offset_ns=$QP_VSYNC_OFFSET_NS
ro.surface_flinger.vsync_sf_event_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.use_phase_offsets_as_durations=0
debug.sf.early_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.early_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.early_gl_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.early_gl_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.high_fps_early_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.high_fps_early_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.high_fps_early_gl_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.high_fps_early_gl_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.high_fps_late_app_phase_offset_ns=$QP_VSYNC_OFFSET_NS
debug.sf.high_fps_late_sf_phase_offset_ns=$QP_VSYNC_OFFSET_NS
ro.surface_flinger.use_content_detection_for_refresh_rate=false
ro.surface_flinger.set_idle_timer_ms=0
ro.surface_flinger.set_touch_timer_ms=0
ro.surface_flinger.set_display_power_timer_ms=0
ro.surface_flinger.force_hwc_copy_for_virtual_displays=false
ro.surface_flinger.enable_frame_rate_override=false
ro.surface_flinger.game_default_frame_rate_override=$QP_TARGET_FPS
persist.graphics.game_default_frame_rate.disabled=true
debug.sf.latch_unsignaled=1
debug.sf.auto_latch_unsignaled=true
debug.sf.disable_backpressure=1
debug.sf.enable_gl_backpressure=0
debug.sf.predict_hwc_composition_strategy=0
ro.input.resampling=0
persist.sys.sf.native_mode=1
ro.sf.disable_blurs=1
dalvik.vm.usejitprofiles=true
dalvik.vm.heapstartsize=16m
dalvik.vm.heapgrowthlimit=$QP_HEAP_GROWTH
dalvik.vm.heapsize=$QP_HEAP_SIZE
dalvik.vm.heapminfree=8m
dalvik.vm.heapmaxfree=32m
dalvik.vm.heaptargetutilization=0.75
dalvik.vm.image-dex2oat-filter=speed
dalvik.vm.dex2oat64.enabled=true
dalvik.vm.dex2oat-threads=$QP_DEX2OAT_THREADS
pm.dexopt.install=speed-profile
pm.dexopt.bg-dexopt=speed-profile
ro.lmk.use_psi=true
ro.lmk.psi_partial_stall_ms=70
ro.lmk.psi_complete_stall_ms=700
ro.lmk.kill_heaviest_task=true
ro.product.manufacturer=$P_MFR
ro.product.brand=$P_BRAND
ro.product.model=$P_MODEL
ro.product.device=$P_DEVICE
ro.product.name=$P_NAME
ro.product.system.manufacturer=$P_MFR
ro.product.system.brand=$P_BRAND
ro.product.system.model=$P_MODEL
ro.product.system.device=$P_DEVICE
ro.product.system.name=$P_NAME
ro.product.system_ext.manufacturer=$P_MFR
ro.product.system_ext.brand=$P_BRAND
ro.product.system_ext.model=$P_MODEL
ro.product.system_ext.device=$P_DEVICE
ro.product.system_ext.name=$P_NAME
ro.product.odm.manufacturer=$P_MFR
ro.product.odm.brand=$P_BRAND
ro.product.odm.model=$P_MODEL
ro.product.odm.device=$P_DEVICE
ro.product.odm.name=$P_NAME
ro.product.product.manufacturer=$P_MFR
ro.product.product.brand=$P_BRAND
ro.product.product.model=$P_MODEL
ro.product.product.device=$P_DEVICE
ro.product.product.name=$P_NAME
ro.product.bliss.manufacturer=$P_MFR
ro.product.bliss.brand=$P_BRAND
ro.product.bliss.model=$P_MODEL
ro.product.bliss.device=$P_DEVICE
ro.product.bliss.name=$P_NAME
ro.product.board=$P_BOARD
ro.hardware.chipname=$P_CHIP
ro.soc.manufacturer=$P_SOC_MFR
ro.soc.model=$P_SOC_MODEL
ro.bliss.cpuname=$P_CPU_HW
ro.build.id=$P_BUILD_ID
ro.build.display.id=$P_DISPLAY_ID
ro.build.version.incremental=$P_INCR
ro.build.type=user
ro.build.tags=release-keys
ro.build.user=android-build
ro.build.host=android-build
ro.build.flavor=$P_FLAVOR
ro.build.description=$P_DESC
ro.build.characteristics=$P_CHARS
ro.build.fingerprint=$P_FP
ro.bootimage.build.fingerprint=$P_FP
ro.odm.build.fingerprint=$P_FP
ro.product.build.fingerprint=$P_FP
ro.system.build.fingerprint=$P_FP
ro.system_ext.build.fingerprint=$P_FP
ro.vendor.build.fingerprint=$P_FP
ro.vendor_dlkm.build.fingerprint=$P_FP
ro.odm_dlkm.build.fingerprint=$P_FP
ro.system_dlkm.build.fingerprint=$P_FP
ro.bliss.fingerprint=$P_FP
ro.bliss.build.status=release-keys
ro.kernel.qemu=0
ro.boot.qemu=0
ro.serialno=$QP_SERIAL
ro.build.version.release=17
ro.build.version.sdk=37
ro.build.version.security_patch=$P_PATCH
ro.vendor.build.security_patch=$P_PATCH
ro.product.locale=$P_LOCALE
ro.qp.timezone=$P_TZ
gsm.sim.operator.alpha=$C_ALPHA
gsm.sim.operator.numeric=$C_NUM
gsm.sim.operator.iso-country=$C_ISO
gsm.operator.alpha=$C_ALPHA
gsm.operator.numeric=$C_NUM
gsm.operator.iso-country=$C_ISO
ro.secure=1
service.adb.root=0
persist.sys.root_access=0
ro.enable.native.bridge.exec64=1
ro.dalvik.vm.native.bridge=libqp_bridge.so
ro.dalvik.vm.isa.arm64=x86_64
ro.enable.native.bridge.exec=1
ro.product.cpu.abilist=x86_64,arm64-v8a,x86
ro.product.cpu.abilist64=x86_64,arm64-v8a
ro.product.cpu.abilist32=x86
ro.berberis.flags=android-mmap-noreserve,disable-ir-check
ro.com.google.gmsversion=17_202606
ro.opa.eligible_device=true
PROPEOF
if grep -q 'QP_DEV_ADB=1' /proc/cmdline; then
    printf 'ro.adb.secure=0\nro.debuggable=1\npersist.sys.usb.config=adb\nservice.adb.tcp.port=5555\n' >> /tmp/qp_device.prop
else
    printf 'ro.adb.secure=1\nro.debuggable=0\npersist.sys.usb.config=none\n' >> /tmp/qp_device.prop
fi

# Apply the same identity across all partitions without rewriting the vendor
# hardware selector. The vendor HAL needs its original board and virtio keys.
for bp in system/build.prop system/vendor/build.prop system/product/etc/build.prop \
    system/system_ext/etc/build.prop system/system_dlkm/etc/build.prop \
    system/vendor/odm/etc/build.prop system/vendor/odm_dlkm/etc/build.prop \
    system/vendor/vendor_dlkm/etc/build.prop; do
    [ -f "$bp" ] || qp_fail "$bp missing"
    out="/dev/.qp_s/bp_$(echo "$bp" | busybox tr / _)"
    busybox awk -F= -v path="$bp" '
        NR==FNR { props[$1]=substr($0,length($1)+2); next }
        path=="system/vendor/build.prop" && (/^ro\.product\.vendor\./ || /^ro\.board\.platform=/ || /virtio/) {
            print; seen[$1]=1; next
        }
        {
            k=$1
            if (k in props) { print k "=" props[k]; seen[k]=1; next }
            if (k ~ /^ro\.[a-z_]+\.build\./) {
                sub(/^ro\.[a-z_]+\.build\./,"ro.build.",k)
                if (k in props) { print $1 "=" props[k]; next }
            }
            if (k ~ /^ro\.[a-z_]+\.product\.cpu\.abilist/) {
                sub(/^ro\.[a-z_]+\.product\./,"ro.product.",k)
                if (k in props) { print $1 "=" props[k]; next }
            }
            print
        }
        END {
            if (path=="system/vendor/build.prop" || path=="system/build.prop")
                for (k in props) if (!(k in seen)) print k "=" props[k]
        }
    ' /tmp/qp_device.prop "$bp" > "$out" || qp_fail "$bp"
    busybox chmod 0644 "$out"
    mount --bind "$out" "$bp" || qp_fail "bind $bp"
done
