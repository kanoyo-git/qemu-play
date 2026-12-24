#!/system/bin/sh
mkdir -p /dev/.qp_realproc /data/local/tmp
chmod 0700 /dev/.qp_realproc
mount -t proc proc /dev/.qp_realproc
REAL_CMD=/dev/.qp_realproc/cmdline
if ! grep -q 'QP_DEV_ADB=1' "$REAL_CMD"; then
    rm -rf /data/adb /data/adbroot
fi
if grep -q "QP_BRIDGE_RULES=" "$REAL_CMD" 2>/dev/null; then
	_r=$(cat "$REAL_CMD" | tr ' ' '\n' | sed -n 's/^QP_BRIDGE_RULES=//p' | head -n 1)
	mkdir -p /data/local/tmp
	: > /data/local/tmp/qp_bridge_rules.conf
	_old_ifs="$IFS"
	IFS=,
	for _e in $_r; do
		_k="${_e%%:*}"
		_v="${_e#*:}"
		[ -n "$_k" ] && [ "$_k" != "$_e" ] && echo "$_k=$_v" >> /data/local/tmp/qp_bridge_rules.conf
	done
	IFS="$_old_ifs"
	chmod 0644 /data/local/tmp/qp_bridge_rules.conf 2>/dev/null || true
fi
