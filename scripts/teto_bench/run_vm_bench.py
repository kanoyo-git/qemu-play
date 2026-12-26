#!/usr/bin/env python3
"""Isolated headless QemuPlay VM benchmark runner for Teto vs Google libndk_translation vs Native x86_64.

SAFETY INVARIANT:
  Never touches ~/.local/share/qemuplay/ or ~/.config/qemuplay/.
  All disposable userdata images, sockets, logs, and reports live strictly under
  ~/.cache/qemuplay/bench/teto_vm/.
"""

from __future__ import annotations

import argparse
import ctypes
import datetime as dt
import fcntl
import json
import math
import os
import re
import shlex
import signal
import socket
import struct
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
HOME = Path.home()
CACHE_ROOT = HOME / ".cache/qemuplay"
BENCH_ROOT = CACHE_ROOT / "bench/teto_vm"
BIN_DIR = BENCH_ROOT / "bin"
RESULTS_DIR = BENCH_ROOT / "results"
SHADERS_DIR = BENCH_ROOT / "shaders"

QEMU_BIN = CACHE_ROOT / "qemu/bin/qemuplay-qemu"
QEMU_LIB_DIR = CACHE_ROOT / "qemu/lib"

FORBIDDEN_ROOTS = (
    (HOME / ".local/share/qemuplay").resolve(),
    (HOME / ".config/qemuplay").resolve(),
)

BENCH_PKG = "com.qemuplay.tetobench"
BENCH_ACTIVITY = f"{BENCH_PKG}/.BenchActivity"
DEVICE_RULES_PATH = "/data/local/tmp/qp_bridge_rules.conf"
DEVICE_JSON_PRIMARY = "/data/local/tmp/teto_bench_result.json"
DEVICE_JSON_FALLBACK = f"/sdcard/Android/data/{BENCH_PKG}/files/teto_bench_result.json"
DEVICE_X86_BIN = "/data/local/tmp/tetobench_x86_64"

RUNTIME_PROFILES = {
    33: {
        "name": "Android 13 (API 33, BlissOS 16.9.7 + VirGL)",
        "kernel": CACHE_ROOT / "kernels/qemuplay-6.1-bzImage",
        "initrd": CACHE_ROOT / "runtime/initrd-gki61.img",
        "system": CACHE_ROOT / "runtime/system.efs",
        "overlay": CACHE_ROOT / "runtime/teto-overlay.img",
        "gapps": None,
        "venus": False,
        "profile_id": "rog_phone_5_a13",
        "serial": "QPBENCH330001",
    },
    37: {
        "name": "Android 17 (API 37, BlissOS 20.2 + Mesa Venus)",
        "kernel": (
            CACHE_ROOT / "kernels/qemuplay-6.12-bzImage"
            if (CACHE_ROOT / "kernels/qemuplay-6.12-bzImage").is_file()
            else CACHE_ROOT / "kernels/gki-android16-6.12-17292244-bzImage"
        ),
        "initrd": CACHE_ROOT / "runtime/initrd-a17-gki612.img",
        "system": CACHE_ROOT / "runtime/system_a17.efs",
        "overlay": CACHE_ROOT / "runtime/a17-dual-bridge.img",
        "gapps": CACHE_ROOT / "runtime/a17-gapps.img",
        "venus": True,
        "profile_id": "rog_phone_5_a17",
        "serial": "QPBENCH370001",
    },
}

GAME_SPECS: dict[str, dict[str, Any]] = {
    "pixelwheels": {
        "apk": CACHE_ROOT / "apks/extra/pixelwheels-1.0.1.apk",
        "obb": None,
        "pkg": "com.agateau.tinywheels.android",
        "activity": "com.agateau.pixelwheels.android.AndroidLauncher",
        "force_arm64_abi": True,
        "warmup_s": 6,
    },
    "supertuxkart": {
        "apk": CACHE_ROOT / "apks/supertuxkart/SuperTuxKart-1.5.apk",
        "obb": None,
        "pkg": "org.supertuxkart.stk",
        "activity": "org.supertuxkart.stk.SuperTuxKartActivity",
        "force_arm64_abi": True,
        "warmup_s": 8,
    },
    "standoff2": {
        "apk": CACHE_ROOT / "apks/standoff2/com.axlebolt.standoff2_base.apk",
        "obb": CACHE_ROOT / "apks/standoff2/main.203992.com.axlebolt.standoff2.obb",
        "pkg": "com.axlebolt.standoff2",
        "activity": "com.google.firebase.MessagingUnityPlayerActivity",
        "force_arm64_abi": False,
        "warmup_s": 12,
    },
}


def assert_isolated_path(path: Path, label: str) -> None:
    resolved = path.resolve()
    bench_resolved = BENCH_ROOT.resolve()
    for bad in FORBIDDEN_ROOTS:
        if resolved == bad or bad in resolved.parents:
            raise RuntimeError(f"SAFETY ABORT: {label} ({resolved}) points inside forbidden path {bad}")
    if resolved != bench_resolved and bench_resolved not in resolved.parents:
        raise RuntimeError(f"SAFETY ABORT: {label} ({resolved}) must stay under {bench_resolved}")


def log(msg: str) -> None:
    ts = dt.datetime.now().strftime("%H:%M:%S")
    print(f"[{ts}] {msg}", flush=True)


def pick_adb_port(preferred: int) -> int:
    def is_free(port: int) -> bool:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                s.bind(("127.0.0.1", port))
                return True
            except OSError:
                return False

    if preferred >= 1024 and is_free(preferred):
        return preferred
    for p in range(5595, 5695):
        if is_free(p):
            return p
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def create_disposable_userdata(path: Path, size_gb: int) -> None:
    assert_isolated_path(path, "userdata_path")
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = path.parent / f".{path.name}.tmp.{os.getpid()}"
    if tmp_path.exists():
        tmp_path.unlink()

    FS_IOC_GETFLAGS = 0x80086601
    FS_IOC_SETFLAGS = 0x40086602
    FS_NOCOW_FL = 0x00800000

    nocow_set = False
    try:
        fd = os.open(str(tmp_path), os.O_CREAT | os.O_TRUNC | os.O_RDWR, 0o644)
        try:
            buf = bytearray(struct.pack("l", 0))
            try:
                fcntl.ioctl(fd, FS_IOC_GETFLAGS, buf, True)
                (flags,) = struct.unpack("l", buf)
                flags |= FS_NOCOW_FL
                fcntl.ioctl(fd, FS_IOC_SETFLAGS, struct.pack("l", flags))
                nocow_set = True
            except OSError:
                pass
        finally:
            os.close(fd)

        if not nocow_set:
            res = subprocess.run(["chattr", "+C", str(tmp_path)], capture_output=True, text=True)
            nocow_set = res.returncode == 0

        os.truncate(str(tmp_path), max(1, size_gb) * 1024 * 1024 * 1024)
        mkfs = subprocess.run(
            [
                "mkfs.ext4",
                "-F",
                "-O",
                "project,quota",
                "-E",
                "lazy_itable_init=0,lazy_journal_init=0",
                "-L",
                "QP_DATA",
                str(tmp_path),
            ],
            capture_output=True,
            text=True,
        )
        if mkfs.returncode != 0:
            raise RuntimeError(f"mkfs.ext4 failed: {mkfs.stderr.strip() or mkfs.stdout.strip()}")
        os.replace(str(tmp_path), str(path))
        log(f"Created disposable ext4 userdata ({size_gb}G, project+quota, nocow={nocow_set}): {path}")
    except Exception:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
        raise


def supports_direct_io_safely(path: Path) -> bool:
    BTRFS_SUPER_MAGIC = 0x9123683E
    FS_IOC_GETFLAGS = 0x80086601
    FS_NOCOW_FL = 0x00800000

    class Statfs(ctypes.Structure):
        _fields_ = [("f_type", ctypes.c_long), ("_pad", ctypes.c_byte * 256)]

    try:
        libc = ctypes.CDLL("libc.so.6")
        st = Statfs()
        if libc.statfs(os.fsencode(path), ctypes.byref(st)) != 0:
            return False
        is_btrfs = (st.f_type & 0xFFFFFFFF) == BTRFS_SUPER_MAGIC
        fd = os.open(str(path), os.O_RDONLY | os.O_DIRECT)
        try:
            if is_btrfs:
                buf = bytearray(struct.pack("l", 0))
                fcntl.ioctl(fd, FS_IOC_GETFLAGS, buf, True)
                (flags,) = struct.unpack("l", buf)
                if (flags & FS_NOCOW_FL) == 0:
                    return False
            return True
        finally:
            os.close(fd)
    except OSError:
        return False


def detect_gpu_env(render_node: Path) -> dict[str, str]:
    env = os.environ.copy()
    ld_prev = env.get("LD_LIBRARY_PATH", "")
    env["LD_LIBRARY_PATH"] = f"{QEMU_LIB_DIR}:{ld_prev}" if ld_prev else str(QEMU_LIB_DIR)

    SHADERS_DIR.mkdir(parents=True, exist_ok=True)
    node_name = render_node.name
    vendor_file = Path(f"/sys/class/drm/{node_name}/device/vendor")
    vendor_id = vendor_file.read_text().strip().lower() if vendor_file.is_file() else ""

    if vendor_id == "0x10de":
        env.update(
            {
                "__NV_PRIME_RENDER_OFFLOAD": "1",
                "__GLX_VENDOR_LIBRARY_NAME": "nvidia",
                "__GL_SYNC_TO_VBLANK": "0",
                "__GL_THREADED_OPTIMIZATIONS": "0",
                "__GL_SHADER_DISK_CACHE": "1",
                "__GL_SHADER_DISK_CACHE_SKIP_CLEANUP": "1",
                "__GL_SHADER_DISK_CACHE_SIZE": "2147483648",
                "__GL_SHADER_DISK_CACHE_PATH": str(SHADERS_DIR),
            }
        )
        nv_egl = Path("/usr/share/glvnd/egl_vendor.d/10_nvidia.json")
        nv_vk = Path("/usr/share/vulkan/icd.d/nvidia_icd.json")
        if nv_egl.is_file():
            env["__EGL_VENDOR_LIBRARY_FILENAMES"] = str(nv_egl)
        if nv_vk.is_file():
            env["VK_ICD_FILENAMES"] = str(nv_vk)
            env["VK_DRIVER_FILES"] = str(nv_vk)
    elif vendor_id in ("0x1002", "0x8086"):
        mesa_egl = Path("/usr/share/glvnd/egl_vendor.d/50_mesa.json")
        if mesa_egl.is_file():
            env["__EGL_VENDOR_LIBRARY_FILENAMES"] = str(mesa_egl)
        env.update(
            {
                "vblank_mode": "0",
                "mesa_glthread": "true",
                "MESA_SHADER_CACHE_DISABLE": "false",
                "MESA_SHADER_CACHE_MAX_SIZE": "2G",
                "MESA_SHADER_CACHE_DIR": str(SHADERS_DIR),
            }
        )
        icd_candidates = (
            ["/usr/share/vulkan/icd.d/radeon_icd.json", "/usr/share/vulkan/icd.d/radeon_icd.x86_64.json"]
            if vendor_id == "0x1002"
            else ["/usr/share/vulkan/icd.d/intel_icd.json", "/usr/share/vulkan/icd.d/intel_icd.x86_64.json"]
        )
        for icd in icd_candidates:
            if Path(icd).is_file():
                env["VK_ICD_FILENAMES"] = icd
                env["VK_DRIVER_FILES"] = icd
                break
    return env


def host_is_amd_cpu() -> bool:
    try:
        return "AuthenticAMD" in Path("/proc/cpuinfo").read_text()
    except OSError:
        return False


def escape_qemu_opt(val: str) -> str:
    return val.replace(",", ",,")


class QmpClient:
    def __init__(self, sock_path: Path, timeout_s: float = 15.0) -> None:
        deadline = time.monotonic() + timeout_s
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            try:
                self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                self.sock.settimeout(5.0)
                self.sock.connect(str(sock_path))
                break
            except OSError as exc:
                last_err = exc
                self.sock.close()
                time.sleep(0.05)
        else:
            raise RuntimeError(f"Timed out connecting to QMP {sock_path}: {last_err}")

        self.rfile = self.sock.makefile("r", encoding="utf-8")
        greeting = self._read_msg()
        if "QMP" not in greeting:
            raise RuntimeError(f"Unexpected QMP greeting: {greeting}")
        self.execute("qmp_capabilities")

    def _read_msg(self) -> dict[str, Any]:
        line = self.rfile.readline()
        if not line:
            raise RuntimeError("EOF on QMP socket")
        return json.loads(line)

    def execute(self, cmd: str, arguments: dict[str, Any] | None = None) -> Any:
        payload: dict[str, Any] = {"execute": cmd}
        if arguments is not None:
            payload["arguments"] = arguments
        self.sock.sendall((json.dumps(payload) + "\r\n").encode("utf-8"))
        while True:
            msg = self._read_msg()
            if "event" in msg:
                continue
            if "return" in msg:
                return msg["return"]
            if "error" in msg:
                raise RuntimeError(f"QMP {cmd} failed: {msg['error']}")

    def close(self) -> None:
        try:
            self.rfile.close()
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass


class AdbClient:
    def __init__(self, port: int) -> None:
        self.serial = f"127.0.0.1:{port}"

    def _run(self, args: list[str], timeout_s: float = 30.0, check: bool = True) -> subprocess.CompletedProcess[str]:
        cmd = ["adb", "-s", self.serial, *args]
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s)
        if check and res.returncode != 0:
            raise RuntimeError(
                f"adb {' '.join(args)} failed (rc={res.returncode}): "
                f"{res.stderr.strip() or res.stdout.strip()}"
            )
        return res

    def connect(self, timeout_s: float = 5.0) -> bool:
        res = subprocess.run(
            ["adb", "connect", self.serial],
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        out = (res.stdout + res.stderr).lower()
        return "connected to" in out or "already connected" in out

    def disconnect(self) -> None:
        subprocess.run(["adb", "disconnect", self.serial], capture_output=True, text=True, timeout=5)

    def shell(self, command: str, timeout_s: float = 30.0, check: bool = True) -> str:
        res = self._run(["shell", command], timeout_s=timeout_s, check=check)
        return res.stdout

    def push(self, local: Path, remote: str, timeout_s: float = 120.0) -> None:
        self._run(["push", str(local), remote], timeout_s=timeout_s, check=True)

    def pull_text(self, remote: str, timeout_s: float = 30.0) -> str | None:
        res = self._run(["shell", f"cat {shlex.quote(remote)} 2>/dev/null"], timeout_s=timeout_s, check=False)
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout
        return None

    def install(self, apk: Path, force_arm64: bool = False, timeout_s: float = 180.0) -> None:
        args = ["install", "-r", "-g"]
        if force_arm64:
            args += ["--abi", "arm64-v8a"]
        args.append(str(apk))
        res = self._run(args, timeout_s=timeout_s, check=False)
        if res.returncode != 0 and force_arm64 and "unknown option" in (res.stderr + res.stdout).lower():
            res = self._run(["install", "-r", "-g", str(apk)], timeout_s=timeout_s, check=False)
        if res.returncode != 0:
            raise RuntimeError(f"adb install {apk.name} failed: {res.stderr.strip() or res.stdout.strip()}")

    def logcat_clear(self) -> None:
        self._run(["logcat", "-c"], timeout_s=10.0, check=False)

    def logcat_dump(self, filters: list[str] | None = None, timeout_s: float = 15.0) -> str:
        args = ["logcat", "-d"]
        if filters:
            args += ["-s", *filters]
        res = self._run(args, timeout_s=timeout_s, check=False)
        return res.stdout


def build_qemu_cmd(
    api: int,
    userdata_path: Path,
    run_dir: Path,
    adb_port: int,
    vcpus: int,
    ram_mb: int,
    render_node: Path,
    overlay_override: Path | None,
    extra_cmdline: str,
) -> tuple[list[str], dict[str, str]]:
    prof = RUNTIME_PROFILES[api]
    kernel: Path = prof["kernel"]
    initrd: Path = prof["initrd"]
    system_efs: Path = prof["system"]
    overlay: Path = overlay_override if overlay_override else prof["overlay"]
    gapps: Path | None = prof["gapps"]

    for p, desc in [
        (QEMU_BIN, "qemuplay-qemu"),
        (kernel, "kernel"),
        (initrd, "initrd"),
        (system_efs, "system.efs"),
        (overlay, "overlay/bridge image"),
    ]:
        if not p.is_file():
            raise FileNotFoundError(f"Missing {desc}: {p}")
    if gapps is not None and not gapps.is_file():
        raise FileNotFoundError(f"Missing GApps image: {gapps}")

    assert_isolated_path(userdata_path, "userdata_path")
    assert_isolated_path(run_dir, "run_dir")

    qmp_sock = run_dir / "qmp.sock"
    serial_sock = run_dir / "serial.sock"
    serial_log = run_dir / "serial.log"
    for sock in (qmp_sock, serial_sock):
        sock.unlink(missing_ok=True)

    prealloc = "prealloc=off" if api == 33 else f"prealloc=on,prealloc-threads={min(max(vcpus, 1), 8)}"
    cpu_flags = (
        "host,+invtsc,+kvmclock,+kvm-steal-time,+kvm-pv-eoi,+kvm-pv-unhalt,"
        "+kvm-pv-tlb-flush,+kvm-pv-ipi,+kvm-poll-control,+kvm-pv-sched-yield,-hypervisor"
    )
    if host_is_amd_cpu():
        cpu_flags += ",+topoext"
    cpu_flags += ",migratable=no,host-cache-info=on,l3-cache=on,host-phys-bits=on,pmu=off"

    gpu_dev = (
        "virtio-gpu-gl-pci,packed=on,disable-legacy=on,edid=off,"
        "xres=1600,yres=900,blob=on,ioeventfd=on,hostmem=2G,max_hostmem=2G"
    )
    if prof["venus"]:
        gpu_dev += ",venus=on"

    data_cache = "none" if supports_direct_io_safely(userdata_path) else "writeback"
    data_queues = min(max(vcpus, 2), 4)

    cmdline_parts = [
        "root=/dev/ram0",
        "8250.nr_uarts=1",
        "console=ttyS0,115200n8",
        "loglevel=3",
        "mitigations=off",
        "audit=0",
        "skew_tick=1",
        "nowatchdog",
        "nmi_watchdog=0",
        "kfence.sample_interval=0",
        "transparent_hugepage=madvise",
        "tsc=reliable",
        "clocksource=tsc",
        "SRC=",
        "DATA=vda",
        "HWC=drm_minigbm",
        "GRALLOC=minigbm_gbm_mesa",
        "GRALLOC4_MINIGBM=1",
        "FFMPEG_HWACCEL_DISABLE=1",
        "SETUPWIZARD=0",
        "DPI=160",
        "video=Virtual-1:1600x900MR@240",
        "QP_TARGET_FPS=240",
        "QP_AUDIO_VOLUME=0",
        "QP_BRIDGE=teto",
        "QP_BRIDGE_RULES=default64:teto",
        f"QP_PROFILE={prof['profile_id']}",
        "QP_CARRIER=310260",
        f"QP_SERIAL={prof['serial']}",
        "QP_NATIVE_YUV=1",
        "androidboot.adb.tcp.port=5555",
        "QP_DEV_ADB=1",
    ]
    if api == 37:
        cmdline_parts += [
            "QP_RAW_SYSTEM=1",
            "QP_VK=virtio",
            "QP_GAPPS=1",
            "androidboot.hardware=bliss_x86_64_tablet",
            "androidboot.verifiedbootstate=green",
            "androidboot.flash.locked=1",
            "androidboot.vbmeta.device_state=locked",
            f"androidboot.serialno={prof['serial']}",
        ]
    if extra_cmdline.strip():
        cmdline_parts.append(extra_cmdline.strip())

    args = [
        str(QEMU_BIN),
        "-name",
        f"QemuPlay-TetoBench-API{api}",
        "-nodefaults",
        "-no-user-config",
        "-rtc",
        "base=utc,clock=host",
        "-machine",
        "q35,accel=kvm,kernel-irqchip=on,vmport=off,hpet=off,i8042=off,smm=off,"
        "mem-merge=off,dump-guest-core=off,smbus=off,sata=off,"
        "x-oem-id=ASUS,x-oem-table-id=LAHAINA,memory-backend=qp_ram",
        "-global",
        "kvm-pit.lost_tick_policy=discard",
        "-object",
        f"memory-backend-memfd,id=qp_ram,size={ram_mb}M,share=on,dump=off,{prealloc}",
        "-cpu",
        cpu_flags,
        "-smp",
        f"{vcpus},sockets=1,cores={vcpus},threads=1",
        "-m",
        f"{ram_mb}M",
        "-vga",
        "none",
    ]
    if Path("/usr/share/qemu/bios-256k.bin").is_file():
        args += ["-L", "/usr/share/qemu"]

    args += [
        "-device",
        gpu_dev,
        "-display",
        f"egl-headless,rendernode={escape_qemu_opt(str(render_node))}",
        "-device",
        "virtio-multitouch-pci,serial=FTS3528A01",
        "-device",
        "virtio-keyboard-pci,serial=GPIOKEYS01",
        "-device",
        "virtio-rng-pci",
        "-audiodev",
        "none,id=qp_audio",
        "-device",
        "virtio-sound-pci,audiodev=qp_audio,streams=1",
        "-netdev",
        f"user,id=qp_net,hostfwd=tcp:127.0.0.1:{adb_port}-:5555,ipv6=off",
        "-device",
        f"virtio-net-pci,packed=on,disable-legacy=on,netdev=qp_net,mac=ac:37:43:be:{api:02d}:01",
        "-object",
        "iothread,id=io_data,aio-max-batch=128",
        "-object",
        "iothread,id=io_ro,poll-max-ns=0",
        "-drive",
        f"id=qp_data,if=none,file={escape_qemu_opt(str(userdata_path))},format=raw,"
        f"cache={data_cache},aio=io_uring,discard=unmap,detect-zeroes=unmap",
        "-device",
        f"virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_data,iothread=io_data,"
        f"num-queues={data_queues},logical_block_size=4096,physical_block_size=4096,"
        f"discard_granularity=4096,serial=UFS001BNCH{api}",
        "-drive",
        f"id=qp_sys,if=none,readonly=on,file={escape_qemu_opt(str(system_efs))},format=raw,cache=writeback,aio=io_uring",
        "-device",
        f"virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_sys,iothread=io_ro,num-queues=2,serial=UFS002BNCH{api}",
        "-drive",
        f"id=qp_ov,if=none,readonly=on,file={escape_qemu_opt(str(overlay))},format=raw,cache=writeback,aio=io_uring",
        "-device",
        f"virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_ov,iothread=io_ro,num-queues=1,serial=UFS003BNCH{api}",
    ]
    if gapps is not None:
        args += [
            "-drive",
            f"id=qp_gapps,if=none,readonly=on,file={escape_qemu_opt(str(gapps))},format=raw,cache=writeback,aio=io_uring",
            "-device",
            f"virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_gapps,iothread=io_ro,num-queues=1,serial=UFS004BNCH{api}",
        ]

    args += [
        "-kernel",
        str(kernel),
        "-initrd",
        str(initrd),
        "-append",
        " ".join(cmdline_parts),
        "-qmp",
        f"unix:{escape_qemu_opt(str(qmp_sock))},server=on,wait=off",
        "-chardev",
        f"socket,id=qp_serial,path={escape_qemu_opt(str(serial_sock))},server=on,wait=off,"
        f"logfile={escape_qemu_opt(str(serial_log))},logappend=off",
        "-serial",
        "chardev:qp_serial",
        "-no-reboot",
    ]
    return args, detect_gpu_env(render_node)


def tail_file(path: Path, lines: int = 40) -> str:
    if not path.is_file():
        return ""
    try:
        data = path.read_text(errors="replace").splitlines()
        return "\n".join(data[-lines:])
    except OSError:
        return ""


def wait_for_boot(
    proc: subprocess.Popen[bytes],
    adb: AdbClient,
    stderr_log: Path,
    serial_log: Path,
    timeout_s: int,
) -> float:
    subprocess.run(["adb", "start-server"], capture_output=True, text=True, timeout=15.0)
    t0 = time.monotonic()
    deadline = t0 + timeout_s
    connected = False
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            raise RuntimeError(
                f"QEMU exited prematurely (rc={rc}).\n"
                f"--- qemu.stderr ---\n{tail_file(stderr_log)}\n"
                f"--- serial.log ---\n{tail_file(serial_log)}"
            )
        try:
            if not connected:
                adb.disconnect()
                connected = adb.connect(timeout_s=5.0)
            if connected:
                res = subprocess.run(
                    ["adb", "-s", adb.serial, "shell", "getprop", "sys.boot_completed"],
                    capture_output=True,
                    text=True,
                    timeout=5.0,
                )
                if res.returncode == 0 and res.stdout.strip() == "1":
                    boot_s = time.monotonic() - t0
                    log(f"Android boot completed in {boot_s:.2f}s (ADB {adb.serial})")
                    # Wait briefly for PackageManager & ActivityManager readiness
                    pm_deadline = time.monotonic() + 45.0
                    while time.monotonic() < pm_deadline:
                        pm = subprocess.run(
                            ["adb", "-s", adb.serial, "shell", "pm", "path", "android"],
                            capture_output=True,
                            text=True,
                            timeout=6.0,
                        )
                        if pm.returncode == 0 and "package:" in pm.stdout:
                            break
                        time.sleep(0.5)
                    adb.shell("input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard; settings put system screen_off_timeout 1800000", check=False)
                    return boot_s
                if "offline" in (res.stderr + res.stdout).lower() or res.returncode != 0:
                    connected = False
        except subprocess.TimeoutExpired:
            connected = False
        time.sleep(1.0)
    raise TimeoutError(
        f"Timed out waiting {timeout_s}s for sys.boot_completed=1.\n"
        f"--- serial.log ---\n{tail_file(serial_log)}"
    )


def write_bridge_rules(adb: AdbClient, pkg: str, mode: str, default_mode: str = "teto") -> None:
    # init creates the initial qp_bridge_rules.conf owned by root:root (0644), while
    # /data/local/tmp is owned by shell:shell (0771). Atomic tmp + mv -f replaces it cleanly.
    content = f"default64={default_mode}\\n{pkg}={mode}\\n"
    tmp_rules = f"{DEVICE_RULES_PATH}.tmp"
    adb.shell(
        f"rm -f {tmp_rules} && printf '{content}' > {tmp_rules} && "
        f"chmod 0644 {tmp_rules} && mv -f {tmp_rules} {DEVICE_RULES_PATH}"
    )
    verify = adb.shell(f"cat {DEVICE_RULES_PATH}")
    expected_line = f"{pkg}={mode}"
    if expected_line not in verify.splitlines():
        raise RuntimeError(f"Failed verifying {DEVICE_RULES_PATH}: got {verify!r}")


def parse_json_from_logcat(log_text: str) -> dict[str, Any] | None:
    chunks: list[str] = []
    collecting = False
    for line in log_text.splitlines():
        if "TETO_BENCH_JSON_BEGIN" in line:
            chunks = []
            collecting = True
            continue
        if "TETO_BENCH_JSON_END" in line:
            collecting = False
            continue
        if collecting and "TETO_BENCH_JSON_CHUNK:" in line:
            chunks.append(line.split("TETO_BENCH_JSON_CHUNK:", 1)[1])
    if not chunks:
        return None
    return json.loads("".join(chunks))


def run_native_x86_64(adb: AdbClient, iters: int) -> dict[str, Any]:
    log(f"Running native x86_64 baseline ({DEVICE_X86_BIN}, iters={iters})...")
    adb.shell(f"rm -f {DEVICE_JSON_PRIMARY}")
    out = adb.shell(
        f"{DEVICE_X86_BIN} --iters {iters} --out {DEVICE_JSON_PRIMARY}",
        timeout_s=240.0,
    )
    for line in out.splitlines():
        if line.startswith(("KERNEL ", "COMPAT ", "TETO_BENCH_DONE")):
            log(f"  [native] {line}")
    raw = adb.pull_text(DEVICE_JSON_PRIMARY)
    if not raw:
        raise RuntimeError("Native x86_64 benchmark did not produce result JSON")
    data = json.loads(raw)
    data["bridge_mode"] = "native_x86_64"
    return data


def run_arm64_bridge(adb: AdbClient, mode: str, iters: int, timeout_s: int = 300) -> dict[str, Any]:
    assert mode in ("teto", "ndk")
    log(f"Running arm64-v8a suite under {mode.upper()} via {BENCH_ACTIVITY} (iters={iters})...")
    adb.shell(f"am force-stop {BENCH_PKG}", check=False)
    write_bridge_rules(adb, BENCH_PKG, mode, default_mode="teto")
    adb.shell(
        f": > {DEVICE_JSON_PRIMARY} && chmod 0666 {DEVICE_JSON_PRIMARY}; "
        f"rm -f {DEVICE_JSON_FALLBACK}",
        check=False,
    )
    adb.logcat_clear()

    start_out = adb.shell(
        f"am start -W -n {BENCH_ACTIVITY} --ei iters {iters}",
        timeout_s=45.0,
    )
    log(f"  [{mode}] am start: {' | '.join(l.strip() for l in start_out.splitlines() if l.strip())}")

    deadline = time.monotonic() + timeout_s
    log_text = ""
    qp_line = None
    done = False
    while time.monotonic() < deadline:
        log_text = adb.logcat_dump(["QPBridge:I", "TetoBench:I", "AndroidRuntime:E", "DEBUG:I", "*:S"])
        for line in log_text.splitlines():
            if f"pkg={BENCH_PKG}" in line and "mode=" in line:
                qp_line = line.strip()
        if "TETO_BENCH_ACTIVITY_COMPLETE" in log_text or "TETO_BENCH_JSON_END" in log_text:
            done = True
            break
        if "TETO_BENCH_ERROR:" in log_text or "FATAL EXCEPTION" in log_text:
            raise RuntimeError(f"Benchmark app crashed under {mode}:\n{log_text[-2000:]}")
        # Check if app process died unexpectedly after launching
        if time.monotonic() - (deadline - timeout_s) > 6.0:
            pid_out = adb.shell(f"pidof {BENCH_PKG}", check=False).strip()
            if not pid_out and "TETO_BENCH_DONE" not in log_text:
                crash_log = adb.logcat_dump(["QPBridge:V", "TetoBench:V", "AndroidRuntime:E", "DEBUG:I", "libc:E", "*:S"])
                raise RuntimeError(f"{BENCH_PKG} process vanished under {mode}:\n{crash_log[-3000:]}")
        time.sleep(0.75)

    if not done:
        raise TimeoutError(f"Timed out waiting {timeout_s}s for {BENCH_PKG} ({mode}). Log:\n{log_text[-2000:]}")

    for line in log_text.splitlines():
        if "KERNEL " in line or "COMPAT " in line or "TETO_BENCH_DONE" in line:
            idx = line.find("TetoBench:")
            log(f"  [{mode}] {line[idx:] if idx >= 0 else line.strip()}")

    if not qp_line or f"mode={mode}" not in qp_line:
        raise RuntimeError(
            f"QPBridge mode verification FAILED for {mode}! Expected 'pkg={BENCH_PKG} mode={mode}', "
            f"got log line: {qp_line!r}"
        )
    log(f"  [{mode}] Verified QPBridge: {qp_line}")

    data: dict[str, Any] | None = None
    for candidate in (DEVICE_JSON_PRIMARY, DEVICE_JSON_FALLBACK):
        raw = adb.pull_text(candidate)
        if raw:
            try:
                data = json.loads(raw)
                break
            except json.JSONDecodeError:
                pass
    if data is None:
        data = parse_json_from_logcat(log_text)
    if data is None:
        raise RuntimeError(f"Could not read benchmark result JSON for {mode}")

    data["bridge_mode"] = mode
    data["qp_bridge_log"] = qp_line
    data["qp_bridge_verified"] = True
    adb.shell(f"am force-stop {BENCH_PKG}", check=False)
    return data


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    k = (len(sorted_vals) - 1) * (pct / 100.0)
    f = math.floor(k)
    c = math.ceil(k)
    if f == c:
        return sorted_vals[int(k)]
    return sorted_vals[f] + (sorted_vals[c] - sorted_vals[f]) * (k - f)


def parse_surfaceflinger_latency(raw: str) -> dict[str, Any]:
    lines = [ln.strip() for ln in raw.splitlines() if ln.strip()]
    if len(lines) < 3:
        return {"frame_count": 0}
    try:
        refresh_ns = int(lines[0])
    except ValueError:
        refresh_ns = 0
    presents_ns: list[int] = []
    for ln in lines[1:]:
        parts = ln.split()
        if len(parts) < 3:
            continue
        try:
            t_app, t_vsync, t_present = int(parts[0]), int(parts[1]), int(parts[2])
        except ValueError:
            continue
        # Filter invalid/pending sentinel timestamps (INT64_MAX or 0)
        ts = t_vsync if 0 < t_vsync < (1 << 60) else t_present
        if 0 < ts < (1 << 60):
            presents_ns.append(ts)
    if len(presents_ns) < 2:
        return {"frame_count": len(presents_ns), "refresh_ns": refresh_ns}

    deltas_ms = [
        (presents_ns[i] - presents_ns[i - 1]) / 1e6
        for i in range(1, len(presents_ns))
        if 0 < (presents_ns[i] - presents_ns[i - 1]) < 2_000_000_000
    ]
    if not deltas_ms:
        return {"frame_count": 0, "refresh_ns": refresh_ns}

    deltas_sorted = sorted(deltas_ms)
    mean_ms = sum(deltas_ms) / len(deltas_ms)
    p50 = percentile(deltas_sorted, 50.0)
    p95 = percentile(deltas_sorted, 95.0)
    p99 = percentile(deltas_sorted, 99.0)
    return {
        "frame_count": len(deltas_ms),
        "refresh_hz": round(1e9 / refresh_ns, 2) if refresh_ns > 0 else None,
        "avg_fps": round(1000.0 / mean_ms, 2) if mean_ms > 0 else 0.0,
        "mean_ms": round(mean_ms, 3),
        "p50_ms": round(p50, 3),
        "p95_ms": round(p95, 3),
        "p99_ms": round(p99, 3),
        "one_percent_low_fps": round(1000.0 / p99, 2) if p99 > 0 else 0.0,
    }


def parse_gfxinfo(raw: str) -> dict[str, Any]:
    out: dict[str, Any] = {}
    patterns = {
        "total_frames": r"Total frames rendered:\s*(\d+)",
        "janky_frames": r"Janky frames:\s*(\d+)",
        "p50_ms": r"50th percentile:\s*(\d+)ms",
        "p90_ms": r"90th percentile:\s*(\d+)ms",
        "p95_ms": r"95th percentile:\s*(\d+)ms",
        "p99_ms": r"99th percentile:\s*(\d+)ms",
    }
    for key, pat in patterns.items():
        m = re.search(pat, raw)
        if m:
            out[key] = int(m.group(1))
    return out


def find_game_sf_layer(adb: AdbClient, pkg: str) -> str | None:
    layers_raw = adb.shell("dumpsys SurfaceFlinger --list", check=False)
    candidates = [ln.strip() for ln in layers_raw.splitlines() if pkg in ln]
    for pref in ("SurfaceView", "BLAST", "Activity", ""):
        for c in candidates:
            if pref in c and "Background" not in c:
                return c
    return candidates[0] if candidates else None


def run_game_benchmarks(adb: AdbClient, game_names: list[str], duration_s: int) -> dict[str, Any]:
    results: dict[str, Any] = {}
    for gname in game_names:
        spec = GAME_SPECS[gname]
        apk: Path = spec["apk"]
        if not apk.is_file():
            log(f"Skipping game {gname}: APK not found at {apk}")
            results[gname] = {"skipped": f"missing APK {apk}"}
            continue

        pkg = spec["pkg"]
        act = spec["activity"]
        log(f"Installing game {gname} ({apk.name}, force_arm64={spec['force_arm64_abi']})...")
        adb.install(apk, force_arm64=spec["force_arm64_abi"])
        if spec["obb"] is not None:
            obb_path: Path = spec["obb"]
            if obb_path.is_file():
                remote_obb_dir = f"/sdcard/Android/obb/{pkg}"
                remote_obb = f"{remote_obb_dir}/{obb_path.name}"
                existing = adb.shell(f"stat -c %s {shlex.quote(remote_obb)} 2>/dev/null || echo 0", check=False).strip()
                if existing != str(obb_path.stat().st_size):
                    log(f"  Pushing OBB ({obb_path.stat().st_size // (1024*1024)} MiB) -> {remote_obb}...")
                    adb.shell(f"mkdir -p {shlex.quote(remote_obb_dir)}")
                    adb.push(obb_path, remote_obb, timeout_s=600.0)
            else:
                log(f"  Warning: OBB missing at {obb_path}")

        game_res: dict[str, Any] = {"pkg": pkg, "modes": {}}
        for mode in ("teto", "ndk"):
            log(f"  Benchmarking {gname} under {mode.upper()}...")
            adb.shell(f"am force-stop {pkg}", check=False)
            write_bridge_rules(adb, pkg, mode, default_mode="teto")
            tomb_before = set(adb.shell("ls -1 /data/tombstones 2>/dev/null", check=False).splitlines())
            adb.logcat_clear()
            adb.shell("dumpsys SurfaceFlinger --latency-clear", check=False)
            adb.shell(f"dumpsys gfxinfo {pkg} reset", check=False)

            t0 = time.monotonic()
            start_out = adb.shell(f"am start -W -n {pkg}/{act}", timeout_s=60.0, check=False)
            wall_ms = round((time.monotonic() - t0) * 1000.0, 2)
            total_m = re.search(r"TotalTime:\s*(\d+)", start_out)
            wait_m = re.search(r"WaitTime:\s*(\d+)", start_out)

            time.sleep(spec["warmup_s"])
            layer = find_game_sf_layer(adb, pkg)
            if layer:
                adb.shell(f"dumpsys SurfaceFlinger --latency-clear {shlex.quote(layer)}", check=False)
            time.sleep(duration_s)

            sf_stats: dict[str, Any] = {"layer": layer, "frame_count": 0}
            if layer:
                sf_raw = adb.shell(f"dumpsys SurfaceFlinger --latency {shlex.quote(layer)}", check=False)
                sf_stats.update(parse_surfaceflinger_latency(sf_raw))
            gfx_raw = adb.shell(f"dumpsys gfxinfo {pkg}", check=False)
            gfx_stats = parse_gfxinfo(gfx_raw)

            logs = adb.logcat_dump(["QPBridge:I", "AndroidRuntime:E", "DEBUG:I", "*:S"])
            qp_lines = [ln.strip() for ln in logs.splitlines() if f"pkg={pkg}" in ln and "mode=" in ln]
            crashes = [
                ln.strip()
                for ln in logs.splitlines()
                if any(tok in ln for tok in ("FATAL EXCEPTION", "Fatal signal", "SIGSEGV", "SIGABRT"))
            ]
            tomb_after = set(adb.shell("ls -1 /data/tombstones 2>/dev/null", check=False).splitlines())
            new_tombs = sorted(tomb_after - tomb_before)
            alive = bool(adb.shell(f"pidof {pkg}", check=False).strip())

            game_res["modes"][mode] = {
                "cold_start_wall_ms": wall_ms,
                "am_total_time_ms": int(total_m.group(1)) if total_m else None,
                "am_wait_time_ms": int(wait_m.group(1)) if wait_m else None,
                "qp_bridge_log": qp_lines[-1] if qp_lines else None,
                "qp_bridge_verified": bool(qp_lines and f"mode={mode}" in qp_lines[-1]),
                "process_alive_at_end": alive,
                "surfaceflinger": sf_stats,
                "gfxinfo": gfx_stats,
                "crash_lines": crashes[:20],
                "new_tombstones": new_tombs,
            }
            adb.shell(f"am force-stop {pkg}", check=False)
            log(
                f"    [{gname}/{mode}] cold={wall_ms}ms alive={alive} "
                f"sf_fps={sf_stats.get('avg_fps')} p99={sf_stats.get('p99_ms')}ms "
                f"1%low={sf_stats.get('one_percent_low_fps')} tombs={len(new_tombs)}"
            )
        results[gname] = game_res
    return results


def build_comparison(runs: dict[str, dict[str, Any]]) -> dict[str, Any]:
    native = runs.get("native")
    teto = runs.get("teto")
    ndk = runs.get("ndk")

    kernel_names: list[str] = []
    for r in (teto, ndk, native):
        if r and "kernels" in r:
            for k in r["kernels"]:
                if k not in kernel_names:
                    kernel_names.append(k)

    rows: dict[str, Any] = {}
    teto_vs_ndk_ratios: list[float] = []
    teto_vs_native_ratios: list[float] = []
    ndk_vs_native_ratios: list[float] = []
    parity_mismatches: list[str] = []

    for k in kernel_names:
        n_k = native["kernels"].get(k) if native else None
        t_k = teto["kernels"].get(k) if teto else None
        d_k = ndk["kernels"].get(k) if ndk else None

        n_ms = n_k["median_ms"] if n_k else None
        t_ms = t_k["median_ms"] if t_k else None
        d_ms = d_k["median_ms"] if d_k else None

        teto_vs_ndk = round(d_ms / t_ms, 3) if (t_ms and d_ms and t_ms > 0) else None
        teto_pct_nat = round((n_ms / t_ms) * 100.0, 2) if (n_ms and t_ms and t_ms > 0) else None
        ndk_pct_nat = round((n_ms / d_ms) * 100.0, 2) if (n_ms and d_ms and d_ms > 0) else None

        if teto_vs_ndk:
            teto_vs_ndk_ratios.append(teto_vs_ndk)
        if teto_pct_nat:
            teto_vs_native_ratios.append(teto_pct_nat / 100.0)
        if ndk_pct_nat:
            ndk_vs_native_ratios.append(ndk_pct_nat / 100.0)

        arm64_checksum_match = None
        if t_k and d_k:
            arm64_checksum_match = t_k["checksum"] == d_k["checksum"]
            if not arm64_checksum_match:
                parity_mismatches.append(k)

        rows[k] = {
            "native_ms": n_ms,
            "teto_ms": t_ms,
            "ndk_ms": d_ms,
            "teto_first_ms": t_k["first_pass_ms"] if t_k else None,
            "ndk_first_ms": d_k["first_pass_ms"] if d_k else None,
            "teto_vs_ndk_speedup": teto_vs_ndk,
            "teto_pct_of_native": teto_pct_nat,
            "ndk_pct_of_native": ndk_pct_nat,
            "arm64_checksum_match": arm64_checksum_match,
            "teto_checksum": t_k["checksum"] if t_k else None,
            "ndk_checksum": d_k["checksum"] if d_k else None,
        }

    def geomean(vals: list[float]) -> float | None:
        pos = [v for v in vals if v > 0]
        if not pos:
            return None
        return math.exp(sum(math.log(v) for v in pos) / len(pos))

    gm_tvn = geomean(teto_vs_ndk_ratios)
    gm_t_nat = geomean(teto_vs_native_ratios)
    gm_d_nat = geomean(ndk_vs_native_ratios)
    return {
        "kernels": rows,
        "geomean_teto_vs_ndk_speedup": round(gm_tvn, 3) if gm_tvn else None,
        "geomean_teto_pct_of_native": round(gm_t_nat * 100.0, 2) if gm_t_nat else None,
        "geomean_ndk_pct_of_native": round(gm_d_nat * 100.0, 2) if gm_d_nat else None,
        "arm64_checksum_mismatches": parity_mismatches,
    }


def print_summary(report: dict[str, Any]) -> None:
    comp = report["comparison"]
    print("\n" + "=" * 104)
    print(f"QemuPlay In-VM Benchmark Summary | API {report['api']} | Boot: {report['boot_time_s']:.2f}s | vCPUs={report['vcpus']} RAM={report['ram_mb']}MB")
    print("=" * 104)
    print(
        f"{'Kernel':<21} {'Native(ms)':>10} {'Teto(ms)':>10} {'NDK(ms)':>10} "
        f"{'Teto/NDK':>9} {'Teto%Nat':>9} {'NDK%Nat':>9} {'ARM64 Par':>10}"
    )
    print("-" * 104)
    for k, row in comp["kernels"].items():
        n_s = f"{row['native_ms']:.2f}" if row["native_ms"] is not None else "-"
        t_s = f"{row['teto_ms']:.2f}" if row["teto_ms"] is not None else "-"
        d_s = f"{row['ndk_ms']:.2f}" if row["ndk_ms"] is not None else "-"
        sp_s = f"{row['teto_vs_ndk_speedup']:.2f}x" if row["teto_vs_ndk_speedup"] is not None else "-"
        tn_s = f"{row['teto_pct_of_native']:.1f}%" if row["teto_pct_of_native"] is not None else "-"
        dn_s = f"{row['ndk_pct_of_native']:.1f}%" if row["ndk_pct_of_native"] is not None else "-"
        par_s = "MATCH" if row["arm64_checksum_match"] is True else ("MISMATCH" if row["arm64_checksum_match"] is False else "-")
        print(f"{k:<21} {n_s:>10} {t_s:>10} {d_s:>10} {sp_s:>9} {tn_s:>9} {dn_s:>9} {par_s:>10}")
    print("-" * 104)
    gm_sp = f"{comp['geomean_teto_vs_ndk_speedup']:.2f}x" if comp["geomean_teto_vs_ndk_speedup"] else "-"
    gm_tn = f"{comp['geomean_teto_pct_of_native']:.1f}%" if comp["geomean_teto_pct_of_native"] else "-"
    gm_dn = f"{comp['geomean_ndk_pct_of_native']:.1f}%" if comp["geomean_ndk_pct_of_native"] else "-"
    print(f"{'GEOMEAN':<21} {'':>10} {'':>10} {'':>10} {gm_sp:>9} {gm_tn:>9} {gm_dn:>9}")

    print("\nCompatibility checks:")
    runs = report["runs"]
    compat_names: list[str] = []
    for m in ("native", "teto", "ndk"):
        if m in runs and "compat" in runs[m]:
            for cname in runs[m]["compat"]:
                if cname not in compat_names:
                    compat_names.append(cname)
    print(f"{'Check':<28} {'Native':>8} {'Teto':>8} {'NDK':>8}   Details (Teto / NDK)")
    print("-" * 104)
    for cname in compat_names:
        vals = {}
        details = {}
        for m in ("native", "teto", "ndk"):
            c = runs.get(m, {}).get("compat", {}).get(cname)
            vals[m] = ("PASS" if c["passed"] else "FAIL") if c else "-"
            details[m] = c["detail"] if c else ""
        det_str = f"teto=[{details['teto']}] | ndk=[{details['ndk']}]" if details["teto"] or details["ndk"] else details["native"]
        print(f"{cname:<28} {vals['native']:>8} {vals['teto']:>8} {vals['ndk']:>8}   {det_str}")
    print("=" * 104)


def shutdown_vm(proc: subprocess.Popen[bytes], qmp_sock: Path, adb: AdbClient) -> None:
    try:
        adb.disconnect()
    except Exception:
        pass
    if proc.poll() is not None:
        return
    log("Shutting down VM cleanly via QMP system_powerdown...")
    try:
        qmp = QmpClient(qmp_sock, timeout_s=5.0)
        try:
            qmp.execute("system_powerdown")
        finally:
            qmp.close()
        try:
            proc.wait(timeout=20.0)
            log(f"VM exited cleanly (rc={proc.returncode})")
            return
        except subprocess.TimeoutExpired:
            log("ACPI powerdown timed out after 20s; sending QMP quit...")
            qmp = QmpClient(qmp_sock, timeout_s=3.0)
            try:
                qmp.execute("quit")
            finally:
                qmp.close()
            proc.wait(timeout=5.0)
            return
    except Exception as exc:
        log(f"QMP shutdown fallback ({exc}); terminating QEMU...")
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5.0)


def ensure_binaries_built(rebuild: bool) -> tuple[Path, Path]:
    apk_path = BIN_DIR / "tetobench.apk"
    x86_path = BIN_DIR / "tetobench_x86_64"
    if rebuild or not apk_path.is_file() or not x86_path.is_file():
        log("Building tetobench artifacts via build_android_bench.sh...")
        res = subprocess.run(["bash", str(SCRIPT_DIR / "build_android_bench.sh")])
        if res.returncode != 0:
            raise RuntimeError(f"build_android_bench.sh failed with exit code {res.returncode}")
    return apk_path, x86_path


def main() -> int:
    parser = argparse.ArgumentParser(description="Isolated QemuPlay VM benchmark runner (Native vs Teto vs NDK)")
    parser.add_argument("--api", type=int, choices=(33, 37), default=33, help="Android API level (33=A13 VirGL, 37=A17 Venus)")
    parser.add_argument("--vcpus", type=int, default=6, help="Guest vCPU count")
    parser.add_argument("--ram-mb", type=int, default=6144, help="Guest RAM in MiB")
    parser.add_argument("--adb-port", type=int, default=5595, help="Preferred host TCP port for ADB forwarding")
    parser.add_argument("--iters", type=int, default=5, help="Timed iterations per benchmark kernel")
    parser.add_argument("--render-node", type=Path, default=Path("/dev/dri/renderD129"), help="Host DRM render node")
    parser.add_argument("--userdata-size-gb", type=int, default=0, help="Disposable userdata size in GiB (0=auto)")
    parser.add_argument("--reuse-userdata", action="store_true", help="Reuse existing disposable userdata_<api>.ext4 instead of recreating fresh")
    parser.add_argument("--rebuild", action="store_true", help="Force rebuild of tetobench.apk and tetobench_x86_64")
    parser.add_argument("--modes", type=str, default="native,teto,ndk", help="Comma-separated modes: native,teto,ndk")
    parser.add_argument("--games", nargs="?", const="all", default=None, help="Optional games benchmark: all or comma list (pixelwheels,supertuxkart,standoff2)")
    parser.add_argument("--game-duration-s", type=int, default=15, help="Sampling window per game in seconds")
    parser.add_argument("--teto-overlay", type=Path, default=None, help="Optional custom teto-overlay.img / a17-dual-bridge.img path")
    parser.add_argument("--extra-cmdline", type=str, default="", help="Extra kernel cmdline parameters")
    parser.add_argument("--boot-timeout-s", type=int, default=180, help="Seconds to wait for sys.boot_completed=1")
    parser.add_argument("--out", type=Path, default=None, help="Output JSON report path")
    args = parser.parse_args()

    modes = [m.strip() for m in args.modes.split(",") if m.strip()]
    for m in modes:
        if m not in ("native", "teto", "ndk"):
            raise SystemExit(f"Unsupported mode: {m}")

    game_list: list[str] = []
    if args.games is not None:
        game_list = list(GAME_SPECS.keys()) if args.games == "all" else [g.strip() for g in args.games.split(",") if g.strip()]
        for g in game_list:
            if g not in GAME_SPECS:
                raise SystemExit(f"Unknown game: {g} (valid: {', '.join(GAME_SPECS)})")

    apk_path, x86_path = ensure_binaries_built(args.rebuild)

    BENCH_ROOT.mkdir(parents=True, exist_ok=True)
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    run_dir = BENCH_ROOT / f"run_api{args.api}"
    run_dir.mkdir(parents=True, exist_ok=True)
    userdata_path = BENCH_ROOT / f"userdata_{args.api}.ext4"
    assert_isolated_path(userdata_path, "userdata_path")
    assert_isolated_path(run_dir, "run_dir")

    size_gb = args.userdata_size_gb if args.userdata_size_gb > 0 else (12 if "standoff2" in game_list else 8)
    if not args.reuse_userdata or not userdata_path.is_file():
        create_disposable_userdata(userdata_path, size_gb)
    else:
        log(f"Reusing isolated disposable userdata: {userdata_path}")

    adb_port = pick_adb_port(args.adb_port)
    qemu_cmd, qemu_env = build_qemu_cmd(
        api=args.api,
        userdata_path=userdata_path,
        run_dir=run_dir,
        adb_port=adb_port,
        vcpus=args.vcpus,
        ram_mb=args.ram_mb,
        render_node=args.render_node,
        overlay_override=args.teto_overlay,
        extra_cmdline=args.extra_cmdline,
    )

    stderr_log = run_dir / "qemu.stderr.log"
    serial_log = run_dir / "serial.log"
    qmp_sock = run_dir / "qmp.sock"
    adb = AdbClient(adb_port)

    log(f"Launching headless VM: {RUNTIME_PROFILES[args.api]['name']}")
    log(f"  ADB=127.0.0.1:{adb_port} | userdata={userdata_path} | render={args.render_node}")

    stderr_fh = open(stderr_log, "wb")
    proc = subprocess.Popen(
        qemu_cmd,
        env=qemu_env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=stderr_fh,
    )

    def _sig_handler(signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt(f"Received signal {signum}")

    prev_term = signal.signal(signal.SIGTERM, _sig_handler)
    try:
        qmp = QmpClient(qmp_sock, timeout_s=20.0)
        try:
            vm_status = qmp.execute("query-status")
            log(f"QMP connected: status={vm_status.get('status')} running={vm_status.get('running')}")
        finally:
            qmp.close()

        boot_time_s = wait_for_boot(proc, adb, stderr_log, serial_log, args.boot_timeout_s)

        # Wait briefly for post-boot background dex2oat / GApps broadcast storms to settle
        # so native, Teto, and NDK timings run under comparable low-noise guest CPU load.
        settle_t0 = time.monotonic()
        settle_busy_pct = 100.0
        while time.monotonic() - settle_t0 < 25.0:
            stat_out = adb.shell(
                "head -n1 /proc/stat; sleep 1; head -n1 /proc/stat",
                check=False,
            ).strip().splitlines()
            if len(stat_out) >= 2:
                try:
                    c1 = [int(x) for x in stat_out[0].split()[1:9]]
                    c2 = [int(x) for x in stat_out[1].split()[1:9]]
                    dtot = sum(c2) - sum(c1)
                    didle = (c2[3] + c2[4]) - (c1[3] + c1[4])
                    if dtot > 0:
                        settle_busy_pct = 100.0 * (dtot - didle) / dtot
                        if settle_busy_pct < 12.0:
                            break
                except (ValueError, IndexError):
                    break
            else:
                break
        log(f"Guest CPU settled in {time.monotonic() - settle_t0:.1f}s (busy={settle_busy_pct:.1f}%)")

        uname_r = adb.shell("uname -r", check=False).strip()
        clocksource = adb.shell(
            "cat /sys/devices/system/clocksource/clocksource0/current_clocksource 2>/dev/null",
            check=False,
        ).strip()
        cpuinfo_hv = adb.shell(
            "grep -c ' hypervisor' /proc/cpuinfo 2>/dev/null || true",
            check=False,
        ).strip()
        kvm_dmesg = adb.shell(
            "dmesg 2>/dev/null | grep -E 'Hypervisor detected|kvm-clock|PV spinlocks|KVM setup async|kvm-stealtime|pv-tlb|haltpoll' | head -n 12",
            check=False,
        ).strip()
        guest_env = {
            "uname_r": uname_r,
            "clocksource": clocksource,
            "cpuinfo_hypervisor_hits": cpuinfo_hv,
            "kvm_paravirt_dmesg": [ln for ln in kvm_dmesg.splitlines() if ln.strip()],
        }
        log(
            f"Guest env: kernel={uname_r} clocksource={clocksource} "
            f"cpuinfo_hv={cpuinfo_hv} kvm_pv_lines={len(guest_env['kvm_paravirt_dmesg'])}"
        )

        if "native" in modes:
            adb.push(x86_path, DEVICE_X86_BIN)
            adb.shell(f"chmod 0755 {DEVICE_X86_BIN}")
        if "teto" in modes or "ndk" in modes:
            log(f"Installing {apk_path.name}...")
            adb.install(apk_path, force_arm64=False)

        runs: dict[str, dict[str, Any]] = {}
        if "native" in modes:
            runs["native"] = run_native_x86_64(adb, args.iters)
        if "teto" in modes:
            runs["teto"] = run_arm64_bridge(adb, "teto", args.iters)
        if "ndk" in modes:
            runs["ndk"] = run_arm64_bridge(adb, "ndk", args.iters)

        games_report: dict[str, Any] = {}
        if game_list:
            games_report = run_game_benchmarks(adb, game_list, args.game_duration_s)

        comparison = build_comparison(runs)
        now_utc = dt.datetime.now(dt.timezone.utc)
        report: dict[str, Any] = {
            "timestamp_utc": now_utc.isoformat(),
            "api": args.api,
            "runtime_name": RUNTIME_PROFILES[args.api]["name"],
            "overlay_image": str(args.teto_overlay or RUNTIME_PROFILES[args.api]["overlay"]),
            "vcpus": args.vcpus,
            "ram_mb": args.ram_mb,
            "render_node": str(args.render_node),
            "adb_port": adb_port,
            "iters": args.iters,
            "boot_time_s": round(boot_time_s, 3),
            "guest_env": guest_env,
            "runs": runs,
            "comparison": comparison,
            "games": games_report,
        }

        stamp = now_utc.strftime("%Y%m%d_%H%M%S")
        out_path = args.out or (RESULTS_DIR / f"vm_bench_api{args.api}_{stamp}.json")
        out_path.parent.mkdir(parents=True, exist_ok=True)
        payload = json.dumps(report, indent=2) + "\n"
        out_path.write_text(payload, encoding="utf-8")
        latest_path = RESULTS_DIR / f"latest_api{args.api}.json"
        latest_path.write_text(payload, encoding="utf-8")

        print_summary(report)
        log(f"Saved report -> {out_path}")
        return 0
    finally:
        signal.signal(signal.SIGTERM, prev_term)
        shutdown_vm(proc, qmp_sock, adb)
        stderr_fh.close()


if __name__ == "__main__":
    raise SystemExit(main())
