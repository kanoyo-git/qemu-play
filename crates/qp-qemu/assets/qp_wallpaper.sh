	_qp_vid_w=""
	_qp_vid_h=""
	for _qp_tok in $(busybox cat /proc/cmdline 2>/dev/null); do
		case "$_qp_tok" in
			video=Virtual-1:*)
				_qp_spec="${_qp_tok#video=Virtual-1:}"
				_qp_spec="${_qp_spec%%@*}"
				_qp_spec="${_qp_spec%%MR*}"
				_qp_spec="${_qp_spec%%M*}"
				_qp_spec="${_qp_spec%%R*}"
				_qp_vid_w="${_qp_spec%x*}"
				_qp_vid_h="${_qp_spec#*x}"
				;;
		esac
	done
	case "$_qp_vid_w" in ''|*[!0-9]*) _qp_vid_w=1600 ;; esac
	case "$_qp_vid_h" in ''|*[!0-9]*) _qp_vid_h=900 ;; esac
	if [ "$_qp_vid_w" -lt 320 ] || [ "$_qp_vid_w" -gt 4096 ]; then _qp_vid_w=1600; fi
	if [ "$_qp_vid_h" -lt 320 ] || [ "$_qp_vid_h" -gt 4096 ]; then _qp_vid_h=900; fi
	_qp_vid_w=$((_qp_vid_w - (_qp_vid_w % 8)))
	_qp_wall_res="${_qp_vid_w}x${_qp_vid_h}"
	_qp_wall_state_file="/android/data/local/tmp/.qp_wallpaper_state"
	_qp_wall_regen=0
	if [ ! -f /android/data/system/users/0/wallpaper ] || [ ! -f "$_qp_wall_state_file" ]; then
		_qp_wall_regen=1
	else
		_qp_wall_state=$(busybox cat "$_qp_wall_state_file" 2>/dev/null || true)
		_qp_ws_ver="${_qp_wall_state%%:*}"
		_qp_ws_rest="${_qp_wall_state#*:}"
		_qp_ws_res="${_qp_ws_rest%%:*}"
		_qp_ws_md5="${_qp_ws_rest#*:}"
		_qp_cur_md5=$(busybox md5sum /android/data/system/users/0/wallpaper 2>/dev/null | busybox awk '{print $1}')
		if [ "$_qp_ws_ver" != "v2" ]; then
			_qp_wall_regen=1
		elif [ -n "$_qp_cur_md5" ] && [ "$_qp_cur_md5" = "$_qp_ws_md5" ] && [ "$_qp_ws_res" != "$_qp_wall_res" ]; then
			_qp_wall_regen=1
		fi
	fi
	if [ "$_qp_wall_regen" = "1" ]; then
		_qp_wall_src=""
		_qp_wall_kind="fallback"
		if [ -x /gki-mods/qp_wallpaper_gen ] && [ -f /gki-mods/qp_emblem.png ]; then
			if /gki-mods/qp_wallpaper_gen /gki-mods/qp_emblem.png /tmp/qp_wall_gen.png "$_qp_vid_w" "$_qp_vid_h"; then
				_qp_wall_src="/tmp/qp_wall_gen.png"
				_qp_wall_kind="adaptive"
			fi
		fi
		if [ -z "$_qp_wall_src" ] && [ -f /gki-mods/qp_wallpaper.png ]; then
			_qp_wall_src="/gki-mods/qp_wallpaper.png"
		fi
		if [ -n "$_qp_wall_src" ]; then
			mkdir -p /android/data/system/users/0
			busybox cp -f "$_qp_wall_src" /android/data/system/users/0/wallpaper
			busybox cp -f "$_qp_wall_src" /android/data/system/users/0/wallpaper_orig
			busybox rm -f /tmp/qp_wall_gen.png /android/data/local/tmp/.qp_wallpaper_v1
			printf '<?xml version="1.0" encoding="utf-8" standalone="yes" ?>\n<wp id="2" width="%s" height="%s" cropLeft="0" cropTop="0" cropRight="%s" cropBottom="%s" name="QemuPlay" />\n' "$_qp_vid_w" "$_qp_vid_h" "$_qp_vid_w" "$_qp_vid_h" > /android/data/system/users/0/wallpaper_info.xml
			busybox chown 1000:1000 /android/data/system/users/0/wallpaper /android/data/system/users/0/wallpaper_orig /android/data/system/users/0/wallpaper_info.xml 2>/dev/null || true
			busybox chmod 0600 /android/data/system/users/0/wallpaper /android/data/system/users/0/wallpaper_orig /android/data/system/users/0/wallpaper_info.xml 2>/dev/null || true
			_qp_new_md5=$(busybox md5sum /android/data/system/users/0/wallpaper 2>/dev/null | busybox awk '{print $1}')
			if [ -n "$_qp_new_md5" ]; then
				printf 'v2:%s:%s\n' "$_qp_wall_res" "$_qp_new_md5" > "$_qp_wall_state_file"
				busybox chmod 0644 "$_qp_wall_state_file"
			fi
			echo "[gki61] installed ${_qp_wall_kind} QemuPlay wallpaper ${_qp_wall_res}"
		fi
	fi
