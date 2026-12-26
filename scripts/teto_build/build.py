#!/usr/bin/env python3
"""Standalone incremental builder for Teto (arm64 -> x86_64):
  - host-tests: Linux x86_64 `berberis_arm64_host_tests` (gtest + DigitalisBench)
  - host-bench: Linux x86_64 custom torture/perf runner (if source provided)
  - android-so: Android x86_64 `libberberis_arm64.so` (A17) and `libberberis_arm64_real.so` (A13)
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
SHIMS_DIR = SCRIPT_DIR / "shims"

CORE_SOURCES = [
    # base
    "base/config_globals.cc",
    "base/exec_region.cc",
    "base/format_buffer.cc",
    "base/large_mmap.cc",
    "base/maps_snapshot.cc",
    "base/mapped_file_fragment.cc",
    "base/memfd_backed_mmap.cc",
    "base/mmap_posix.cc",
    "base/prctl_helpers.cc",
    "base/tracing.cc",
    "base/raw_syscall_x86_64.S",
    # assembler & instrument
    "assembler/machine_code.cc",
    "instrument/instrument.cc",
    # intrinsics
    "intrinsics/riscv64_to_x86_64/constants_pool.cc",
    # runtime_primitives
    "runtime_primitives/code_pool.cc",
    "runtime_primitives/crash_reporter.cc",
    "runtime_primitives/exec_region_anonymous.cc",
    "runtime_primitives/guest_code_region.cc",
    "runtime_primitives/guest_function_wrapper_impl.cc",
    "runtime_primitives/host_entries.cc",
    "runtime_primitives/host_function_wrapper_impl.cc",
    "runtime_primitives/known_guest_function_wrapper.cc",
    "runtime_primitives/platform.cc",
    "runtime_primitives/profiler_interface.cc",
    "runtime_primitives/recovery_code.cc",
    "runtime_primitives/signal_queue.cc",
    "runtime_primitives/translation_cache.cc",
    "runtime_primitives/virtual_guest_call_frame.cc",
    "runtime_primitives/memory_region_reservation.cc",
    "runtime_primitives/checks_arm64.cc",
    "runtime_primitives/interpret_helpers_arm64.cc",
    "runtime_primitives/virtual_guest_call_frame_arm64.cc",
    # backend
    "backend/common/lifetime_analysis.cc",
    "backend/common/machine_ir_debug.cc",
    "backend/common/machine_ir_opt.cc",
    "backend/common/reg_alloc.cc",
    "backend/x86_64/code.cc",
    "backend/x86_64/code_debug.cc",
    "backend/x86_64/code_emit.cc",
    "backend/x86_64/code_gen.cc",
    "backend/x86_64/context_liveness_analyzer.cc",
    "backend/x86_64/insn_folding.cc",
    "backend/x86_64/liveness_analyzer.cc",
    "backend/x86_64/local_guest_context_optimizer.cc",
    "backend/x86_64/loop_guest_context_optimizer.cc",
    "backend/x86_64/machine_ir_analysis.cc",
    "backend/x86_64/machine_ir_check.cc",
    "backend/x86_64/machine_ir_opt.cc",
    "backend/x86_64/read_flags_optimizer.cc",
    "backend/x86_64/rename_copy_uses.cc",
    "backend/x86_64/rename_vregs.cc",
    # code_gen_lib
    "code_gen_lib/all_to_x86_64/code_gen_lib.cc",
    "code_gen_lib/arm64_to_x86_64/gen_wrapper.cc",
    # guest_abi & guest_state
    "guest_abi/arm64/guest_call.cc",
    "guest_state/guest_state.cc",
    "guest_state/arm64/get_cpu_state.cc",
    "guest_state/arm64/guest_state_arch.cc",
    # guest_os_primitives
    "guest_os_primitives/guest_map_shadow.cc",
    "guest_os_primitives/guest_signal_action.cc",
    "guest_os_primitives/guest_signal_handling.cc",
    "guest_os_primitives/guest_thread.cc",
    "guest_os_primitives/guest_thread_clone.cc",
    "guest_os_primitives/guest_thread_key.cc",
    "guest_os_primitives/guest_thread_manager.cc",
    "guest_os_primitives/guest_thread_map.cc",
    "guest_os_primitives/guest_thread_pthread_create.cc",
    "guest_os_primitives/unmap_and_exit_x86_64.S",
    "guest_os_primitives/guest_signal_action_arch.cc",
    "guest_os_primitives/guest_signal_handling_arch.cc",
    "guest_os_primitives/guest_thread_pthread_create_arch.cc",
    "guest_os_primitives/arm64/gen_syscall_numbers_x86_64.cc",
    "guest_os_primitives/arm64/guest_setjmp.cc",
    "guest_os_primitives/arm64/guest_signal.cc",
    # kernel_api
    "kernel_api/exec_emulation.cc",
    "kernel_api/fcntl_emulation.cc",
    "kernel_api/main_executable_real_path_emulation.cc",
    "kernel_api/sys_ptrace_emulation.cc",
    "kernel_api/unistd_emulation.cc",
    "kernel_api/open_emulation.cc",
    "kernel_api/sigevent_emulation.cc",
    "kernel_api/sys_mman_emulation.cc",
    "kernel_api/sys_prctl_emulation.cc",
    "kernel_api/runtime_bridge.cc",
    "kernel_api/arm64/open_emulation.cc",
    "kernel_api/arm64/epoll_emulation.cc",
    "kernel_api/arm64/ptrace_regset.cc",
    "kernel_api/arm64/syscall_emulation_arch.cc",
    "kernel_api/arm64/syscall_emulation.cc",
    # interpreter, lite, heavy, runtime, proxy_loader
    "interpreter/arm64/interpreter-main.cc",
    "interpreter/arm64/faulty_memory_accesses_x86_64.cc",
    "lite_translator/arm64_to_x86_64/lite_translate_region.cc",
    "lite_translator/arm64_to_x86_64/lite_translator.cc",
    "heavy_optimizer/arm64/frontend.cc",
    "heavy_optimizer/arm64/heavy_optimize_region.cc",
    "runtime/berberis.cc",
    "runtime/execute_guest.cc",
    "runtime/execute_guest_call.cc",
    "runtime/runtime_library.cc",
    "runtime/translator.cc",
    "runtime/runtime_library_x86_64.cc",
    "runtime/arm64/init_guest_arch.cc",
    "runtime/arm64/run_guest_call.cc",
    "runtime/arm64/translator.cc",
    "runtime/arm64/translator_x86_64.cc",
    "proxy_loader/proxy_loader.cc",
    "proxy_loader/proxy_library_builder.cc",
]

ARM64_INTRINSICS_INIT_SOURCE = "intrinsics/arm64_to_all/intrinsics.cc"

HOST_TEST_SOURCES = [
    "test_utils/tests_main.cc",
    "heavy_optimizer/arm64/frontend_tests.cc",
    "heavy_optimizer/arm64/heavy_differential_fuzz_tests.cc",
    "heavy_optimizer/arm64/heavy_memory_differential_fuzz_tests.cc",
    "heavy_optimizer/arm64/tier_coverage_test.cc",
    "lite_translator/arm64_to_x86_64/differential_fuzz_tests.cc",
    "lite_translator/arm64_to_x86_64/memory_differential_fuzz_tests.cc",
    "lite_translator/arm64_to_x86_64/lite_translate_region_bench.cc",
    "lite_translator/arm64_to_x86_64/lite_translate_region_exec_tests.cc",
    "lite_translator/arm64_to_x86_64/decoder_objdump_diff_test.cc",
    "kernel_api/arm64/futex_eintr_test.cc",
    "kernel_api/arm64/linker_redirect_test.cc",
    "kernel_api/arm64/mmap_bss_zero_test.cc",
    "kernel_api/arm64/mmap_noreserve_test.cc",
    "kernel_api/arm64/seccomp_neuter_test.cc",
    "guest_os_primitives/arm64/guest_signal_action_dual_abi_test.cc",
    "guest_os_primitives/arm64/breakpoint_ptrace_test.cc",
    "guest_os_primitives/arm64/ucontext_layout_test.cc",
    "jni/guest_jni_table_test.cc",
    "android_api/digitalis_extra_proxy/camera2ndk_shared_capture_callbacks_test.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_proxy_no_crash_test.cc",
    "android_api/digitalis_extra_proxy/named_trampoline_override.cc",
    "android_api/digitalis_extra_proxy/named_trampoline_override_test.cc",
    "decoder/arm64_test/decoder_test.cc",
    "interpreter/arm64/interpreter_memory_semantics_test.cc",
    "interpreter/arm64/interpreter_only_families_test.cc",
    "runtime/arm64/ic_ivau_invalidation_test.cc",
    "runtime/arm64/translator_x86_64_test.cc",
    "runtime/arm64/execute_guest_test.cc",
    "guest_abi/arm64/guest_arguments_test.cc",
    "guest_abi/arm64/guest_params_test.cc",
    "guest_abi/arm64/guest_function_wrapper_test.cc",
    "guest_abi/arm64/host_function_wrapper_test.cc",
    "guest_abi/arm64/trampoline_func_generator_test_arm64.cc",
    "guest_state/arm64/get_cpu_state_test.cc",
]

ANDROID_EXTRA_SOURCES = [
    "runtime_primitives/exec_region_elf_backed.cc",
    "tiny_loader/tiny_loader.cc",
    "tiny_loader/tiny_symbol_table.cc",
    "guest_loader/app_process.cc",
    "guest_loader/guest_loader.cc",
    "guest_loader/linker_callbacks.cc",
    "guest_loader/linker_debug.cc",
    "guest_loader/arm64/guest_loader_arch.cc",
    "guest_loader/arm64/linker_callbacks_arch.cc",
    "jni/guest_jni_trampolines.cc",
    "jni/jni_trampolines.cc",
    "native_activity/native_activity_wrapper.cc",
    "native_bridge/native_bridge.cc",
    "native_bridge/arm64/native_bridge.cc",
    "native_bridge/arm64/digitalis_app_support.cc",
    "android_api/digitalis_extra_proxy/named_trampoline_override.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libc_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libm_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libnativehelper_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libbinder_ndk_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libcamera2ndk_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libegl_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libglesv2_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libnativewindow_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_extra_libwebviewchromium_plat_support_trampolines.cc",
    "android_api/digitalis_extra_proxy/digitalis_host_call_redirect.cc",
]

MODULE_INCLUDES = [
    "assembler/include",
    "backend/include",
    "backend/testing/include",
    "base/include",
    "calling_conventions/include",
    "code_gen_lib/include",
    "code_gen_lib/arm64_to_all/include",
    "decoder/include",
    "device_arch_info/include",
    "guest_abi/include",
    "guest_abi/arm64/include",
    "guest_loader/include",
    "guest_os_primitives/include",
    "guest_os_primitives/arm64/include",
    "guest_state/include",
    "guest_state/arm64/include",
    "heavy_optimizer/arm64/include",
    "instrument/include",
    "interpreter/include",
    "intrinsics/include",
    "intrinsics/all_to_x86_32_or_x86_64/include",
    "intrinsics/all_to_x86_64/include",
    "intrinsics/riscv64_to_all/include",
    "intrinsics/riscv64_to_x86_64/include",
    "jni/include",
    "kernel_api/include",
    "lite_translator/include",
    "native_activity/include",
    "native_bridge/include",
    "proxy_loader/include",
    "runtime/include",
    "runtime_primitives/include",
    "tiny_loader/include",
    "test_utils/include",
    "android_api/digitalis_extra_proxy/include",
    # Local module headers
    "heavy_optimizer/arm64",
    "guest_os_primitives",
    "guest_os_primitives/arm64",
    "kernel_api",
    "kernel_api/arm64",
    "lite_translator",
    "jni",
    "android_api/digitalis_extra_proxy",
    "guest_loader",
    "native_bridge",
]


def run(cmd: list[str], env: dict[str, str] | None = None, cwd: Path | None = None) -> None:
    res = subprocess.run(cmd, env=env, cwd=cwd)
    if res.returncode != 0:
        raise SystemExit(f"Command failed ({res.returncode}): {' '.join(cmd)}")


def find_ndk() -> Path:
    env_ndk = os.environ.get("ANDROID_NDK_HOME") or os.environ.get("NDK_HOME")
    if env_ndk and Path(env_ndk).is_dir():
        return Path(env_ndk)
    ndk_root = Path.home() / ".local/android-sdk/ndk"
    if ndk_root.is_dir():
        versions = sorted(ndk_root.iterdir(), reverse=True)
        for v in versions:
            if (v / "toolchains/llvm/prebuilt/linux-x86_64/bin").is_dir():
                return v
    raise SystemExit("Android NDK not found under ~/.local/android-sdk/ndk")


def newest_mtime(paths: list[Path]) -> float:
    return max((p.stat().st_mtime for p in paths if p.exists()), default=0.0)


def run_codegen(teto: Path, gen_dir: Path, build_dir: Path) -> None:
    gen_dir.mkdir(parents=True, exist_ok=True)
    for sub in [
        "berberis/assembler",
        "berberis/intrinsics/all_to_x86_32_or_x86_64",
        "berberis/intrinsics/all_to_x86_64",
        "berberis/intrinsics/riscv64_to_x86_64",
        "berberis/device_arch_info/x86_32_or_x86_64",
        "berberis/device_arch_info/x86_64",
        "berberis/device_arch_info/all_to_x86_32_or_x86_64",
        "berberis/device_arch_info/all_to_x86_64",
    ]:
        (gen_dir / sub).mkdir(parents=True, exist_ok=True)

    py_env = os.environ.copy()
    py_env["PYTHONPATH"] = os.pathsep.join(
        str(teto / p) for p in ["assembler", "backend", "device_arch_info", "intrinsics"]
    )

    jobs: list[tuple[list[Path], list[Path], list[str]]] = [
        (
            [
                teto / "assembler/gen_asm.py",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
            ],
            [
                gen_dir / "berberis/assembler/gen_assembler_x86_32_or_x86_64-inl.h",
                gen_dir / "berberis/assembler/gen_assembler_x86_64-inl.h",
            ],
            [
                sys.executable,
                str(teto / "assembler/gen_asm.py"),
                "--binary-assembler",
                str(gen_dir / "berberis/assembler/gen_assembler_x86_32_or_x86_64-inl.h"),
                str(gen_dir / "berberis/assembler/gen_assembler_x86_64-inl.h"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
            ],
        ),
        (
            [
                teto / "assembler/gen_asm.py",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
            ],
            [gen_dir / "berberis/assembler/gen_assembler_x86_64-using-inl.h"],
            [
                sys.executable,
                str(teto / "assembler/gen_asm.py"),
                "--using",
                str(gen_dir / "berberis/assembler/gen_assembler_x86_64-using-inl.h"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
            ],
        ),
        (
            [
                teto / "assembler/gen_asm.py",
                teto / "assembler/instructions/insn_def_x86.json",
            ],
            [gen_dir / "berberis/assembler/gen_assembler_x86_common-using-inl.h"],
            [
                sys.executable,
                str(teto / "assembler/gen_asm.py"),
                "--using",
                str(gen_dir / "berberis/assembler/gen_assembler_x86_common-using-inl.h"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
            ],
        ),
        (
            [
                teto / "assembler/gen_asm.py",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
            ],
            [
                gen_dir / "gen_text_assembler_common_x86-inl.h",
                gen_dir / "gen_text_assembler_x86_64-inl.h",
            ],
            [
                sys.executable,
                str(teto / "assembler/gen_asm.py"),
                "--text-assembler",
                str(gen_dir / "gen_text_assembler_common_x86-inl.h"),
                str(gen_dir / "gen_text_assembler_x86_64-inl.h"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
            ],
        ),
        (
            [
                teto / "assembler/gen_asm.py",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
            ],
            [
                gen_dir / "gen_verifier_assembler_common_x86-inl.h",
                gen_dir / "gen_verifier_assembler_x86_64-inl.h",
            ],
            [
                sys.executable,
                str(teto / "assembler/gen_asm.py"),
                "--verifier-assembler",
                str(gen_dir / "gen_verifier_assembler_common_x86-inl.h"),
                str(gen_dir / "gen_verifier_assembler_x86_64-inl.h"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
            ],
        ),
        (
            [
                teto / "assembler/gen_asm.py",
                teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json",
                teto / "intrinsics/all_to_x86_64/macro_def.json",
                teto / "intrinsics/riscv64_to_x86_64/macro_def.json",
            ],
            [
                gen_dir / "berberis/intrinsics/all_to_x86_32_or_x86_64/macro_assembler_interface-inl.h",
                gen_dir / "berberis/intrinsics/all_to_x86_64/macro_assembler_interface-inl.h",
                gen_dir / "berberis/intrinsics/riscv64_to_x86_64/macro_assembler_interface-inl.h",
            ],
            [
                sys.executable,
                str(teto / "assembler/gen_asm.py"),
                "--binary-assembler",
                str(gen_dir / "berberis/intrinsics/all_to_x86_32_or_x86_64/macro_assembler_interface-inl.h"),
                str(gen_dir / "berberis/intrinsics/all_to_x86_64/macro_assembler_interface-inl.h"),
                str(gen_dir / "berberis/intrinsics/riscv64_to_x86_64/macro_assembler_interface-inl.h"),
                str(teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json"),
                str(teto / "intrinsics/all_to_x86_64/macro_def.json"),
                str(teto / "intrinsics/riscv64_to_x86_64/macro_def.json"),
            ],
        ),
        (
            [
                teto / "device_arch_info/gen_device_insn_info.py",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
                teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json",
                teto / "intrinsics/all_to_x86_64/macro_def.json",
            ],
            [
                gen_dir / "berberis/device_arch_info/x86_32_or_x86_64/device_insn_info-inl.h",
                gen_dir / "berberis/device_arch_info/x86_64/device_insn_info-inl.h",
                gen_dir / "berberis/device_arch_info/all_to_x86_32_or_x86_64/device_insn_info-inl.h",
                gen_dir / "berberis/device_arch_info/all_to_x86_64/device_insn_info-inl.h",
            ],
            [
                sys.executable,
                str(teto / "device_arch_info/gen_device_insn_info.py"),
                str(gen_dir / "berberis/device_arch_info/x86_32_or_x86_64/device_insn_info-inl.h"),
                str(gen_dir / "berberis/device_arch_info/x86_64/device_insn_info-inl.h"),
                str(gen_dir / "berberis/device_arch_info/all_to_x86_32_or_x86_64/device_insn_info-inl.h"),
                str(gen_dir / "berberis/device_arch_info/all_to_x86_64/device_insn_info-inl.h"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
                str(teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json"),
                str(teto / "intrinsics/all_to_x86_64/macro_def.json"),
            ],
        ),
        (
            [
                teto / "device_arch_info/gen_reg_class.py",
                teto / "device_arch_info/x86_64/reg_class_def.json",
            ],
            [gen_dir / "berberis/device_arch_info/x86_64/machine_reg_class-inl.h"],
            [
                sys.executable,
                str(teto / "device_arch_info/gen_reg_class.py"),
                str(gen_dir / "berberis/device_arch_info/x86_64/machine_reg_class-inl.h"),
                str(teto / "device_arch_info/x86_64/reg_class_def.json"),
            ],
        ),
        (
            [
                teto / "backend/gen_lir.py",
                teto / "backend/x86_64/lir_instructions.json",
                teto / "intrinsics/arm64_to_x86_64/machine_ir_intrinsic_binding.json",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
                teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json",
                teto / "intrinsics/all_to_x86_64/macro_def.json",
            ],
            [
                gen_dir / "insn-inl_x86_64.h",
                gen_dir / "machine_info_x86_64-inl.h",
                gen_dir / "machine_opcode_x86_64-inl.h",
                gen_dir / "gen_machine_ir_x86_64-inl.h",
            ],
            [
                sys.executable,
                str(teto / "backend/gen_lir.py"),
                "--headers",
                str(gen_dir / "insn-inl_x86_64.h"),
                str(gen_dir / "machine_info_x86_64-inl.h"),
                str(gen_dir / "machine_opcode_x86_64-inl.h"),
                str(gen_dir / "gen_machine_ir_x86_64-inl.h"),
                str(teto / "backend/x86_64/lir_instructions.json"),
                str(teto / "intrinsics/arm64_to_x86_64/machine_ir_intrinsic_binding.json"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
                str(teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json"),
                str(teto / "intrinsics/all_to_x86_64/macro_def.json"),
            ],
        ),
        (
            [
                teto / "intrinsics/gen_intrinsics.py",
                teto / "intrinsics/riscv64_to_all/intrinsic_def.json",
                teto / "intrinsics/riscv64_to_x86_64/machine_ir_intrinsic_binding.json",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
                teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json",
                teto / "intrinsics/all_to_x86_64/macro_def.json",
                teto / "intrinsics/riscv64_to_x86_64/macro_def.json",
            ],
            [
                gen_dir / "berberis/intrinsics/intrinsics-inl.h",
                gen_dir / "berberis/intrinsics/intrinsics_process_bindings-inl.h",
                gen_dir / "berberis/intrinsics/interpreter_intrinsics_hooks-inl.h",
                gen_dir / "berberis/intrinsics/translator_intrinsics_hooks-inl.h",
                gen_dir / "berberis/intrinsics/demultiplexer_intrinsics_hooks-inl.h",
                gen_dir / "berberis/intrinsics/mock_semantics_listener_intrinsics_hooks-inl.h",
            ],
            [
                sys.executable,
                str(teto / "intrinsics/gen_intrinsics.py"),
                "--public_headers",
                str(gen_dir / "berberis/intrinsics/intrinsics-inl.h"),
                str(gen_dir / "berberis/intrinsics/intrinsics_process_bindings-inl.h"),
                str(gen_dir / "berberis/intrinsics/interpreter_intrinsics_hooks-inl.h"),
                str(gen_dir / "berberis/intrinsics/translator_intrinsics_hooks-inl.h"),
                str(gen_dir / "berberis/intrinsics/demultiplexer_intrinsics_hooks-inl.h"),
                str(gen_dir / "berberis/intrinsics/mock_semantics_listener_intrinsics_hooks-inl.h"),
                str(teto / "intrinsics/riscv64_to_all/intrinsic_def.json"),
                str(teto / "intrinsics/riscv64_to_x86_64/machine_ir_intrinsic_binding.json"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
                str(teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json"),
                str(teto / "intrinsics/all_to_x86_64/macro_def.json"),
                str(teto / "intrinsics/riscv64_to_x86_64/macro_def.json"),
            ],
        ),
        (
            [
                teto / "intrinsics/gen_intrinsics.py",
                teto / "intrinsics/riscv64_to_all/intrinsic_def.json",
                teto / "intrinsics/riscv64_to_x86_64/machine_ir_intrinsic_binding.json",
                teto / "assembler/instructions/insn_def_x86.json",
                teto / "assembler/instructions/insn_def_x86_64.json",
                teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json",
                teto / "intrinsics/all_to_x86_64/macro_def.json",
                teto / "intrinsics/riscv64_to_x86_64/macro_def.json",
            ],
            [gen_dir / "text_asm_intrinsics_process_bindings-inl.h"],
            [
                sys.executable,
                str(teto / "intrinsics/gen_intrinsics.py"),
                "--text_asm_intrinsics_bindings",
                str(gen_dir / "text_asm_intrinsics_process_bindings-inl.h"),
                str(teto / "intrinsics/riscv64_to_all/intrinsic_def.json"),
                str(teto / "intrinsics/riscv64_to_x86_64/machine_ir_intrinsic_binding.json"),
                str(teto / "assembler/instructions/insn_def_x86.json"),
                str(teto / "assembler/instructions/insn_def_x86_64.json"),
                str(teto / "intrinsics/all_to_x86_32_or_x86_64/macro_def.json"),
                str(teto / "intrinsics/all_to_x86_64/macro_def.json"),
                str(teto / "intrinsics/riscv64_to_x86_64/macro_def.json"),
            ],
        ),
        (
            [teto / "jni/gen_jni_trampolines.py", teto / "jni/api.json"],
            [gen_dir / "jni_trampolines-inl.h"],
            [
                sys.executable,
                str(teto / "jni/gen_jni_trampolines.py"),
                str(gen_dir / "jni_trampolines-inl.h"),
                str(teto / "jni/api.json"),
            ],
        ),
    ]

    for ins, outs, cmd in jobs:
        if all(o.exists() for o in outs) and min(o.stat().st_mtime for o in outs) >= newest_mtime(ins):
            continue
        run(cmd, env=py_env)

    # Step 2: build & run gen_riscv64_to_x86_64_intrinsics -> intrinsics.h
    intrinsics_h = gen_dir / "berberis/intrinsics/intrinsics.h"
    gen_tool = build_dir / "tools/gen_riscv64_to_x86_64_intrinsics"
    tool_inputs = [
        teto / "intrinsics/gen_text_asm_intrinsics.cc",
        teto / "intrinsics/riscv64_to_x86_64/constants_pool.cc",
        gen_dir / "text_asm_intrinsics_process_bindings-inl.h",
        gen_dir / "gen_text_assembler_x86_64-inl.h",
        gen_dir / "berberis/intrinsics/intrinsics-inl.h",
    ]
    if not intrinsics_h.exists() or intrinsics_h.stat().st_mtime < newest_mtime(tool_inputs):
        gen_tool.parent.mkdir(parents=True, exist_ok=True)
        # Work around GCC 16 libstdc++ C++20 std::optional constraint recursion with Register(optional<Register>).
        va_src = teto / "intrinsics/all_to_x86_32_or_x86_64/include/berberis/intrinsics/all_to_x86_32_or_x86_64/verifier_assembler_x86_32_or_x86_64.h"
        va_dst = gen_dir / "berberis/intrinsics/all_to_x86_32_or_x86_64/verifier_assembler_x86_32_or_x86_64.h"
        va_dst.parent.mkdir(parents=True, exist_ok=True)
        va_text = va_src.read_text()
        opt_reg_pre = """  struct OptReg {
    bool has_val_ = false;
    int arg_no_ = -1;
    device_arch_info::RegBindingKind binding_kind_ = device_arch_info::kUse;
    constexpr OptReg() = default;
    constexpr OptReg(std::nullopt_t) {}
    template <typename R>
    constexpr OptReg(const R& r) : has_val_(true), arg_no_(r.arg_no()), binding_kind_(r.get_binding_kind()) {}
    constexpr bool has_value() const { return has_val_; }
    constexpr explicit operator bool() const { return has_val_; }
  };

"""
        va_text = va_text.replace("  class Register {\n", opt_reg_pre + "  class Register {\n", 1)
        va_text = va_text.replace(
            "    constexpr Register(std::optional<Register> reg)\n        : Register(reg.has_value() ? *reg : (FATAL(\"attempt to use undeclared register\"), *reg)) {}",
            "    constexpr Register(OptReg reg)\n        : Register(reg.has_value() ? Register(reg.arg_no_, reg.binding_kind_) : (FATAL(\"attempt to use undeclared register\"), Register(0, device_arch_info::kUse))) {}",
        )
        va_text = va_text.replace("std::optional<Register>", "OptReg")
        va_dst.write_text(va_text)

        tool_srcs = [
            teto / "intrinsics/gen_text_asm_intrinsics.cc",
            teto / "intrinsics/riscv64_to_x86_64/constants_pool.cc",
            teto / "base/config_globals.cc",
            teto / "base/mmap_posix.cc",
            teto / "base/prctl_helpers.cc",
            teto / "base/raw_syscall_x86_64.S",
            teto / "base/tracing.cc",
            SHIMS_DIR / "src/android_base_shim.cc",
            SHIMS_DIR / "src/host_log_shim.cc",
        ]
        inc = [
            f"-I{gen_dir}",
            f"-I{SHIMS_DIR / 'common'}",
            f"-I{SHIMS_DIR / 'host'}",
            f"-I{teto / 'intrinsics/riscv64_to_x86_64'}",
            f"-I{teto / 'intrinsics/include'}",
            f"-I{teto / 'intrinsics/all_to_x86_32_or_x86_64/include'}",
            f"-I{teto / 'intrinsics/all_to_x86_64/include'}",
            f"-I{teto / 'intrinsics/riscv64_to_all/include'}",
            f"-I{teto / 'intrinsics/riscv64_to_x86_64/include'}",
            f"-I{teto / 'assembler/include'}",
            f"-I{teto / 'base/include'}",
            f"-I{teto / 'device_arch_info/include'}",
            f"-I{teto / 'runtime_primitives/include'}",
            f"-I{teto / 'guest_state/include'}",
        ]
        cmd = [
            "clang++",
            "-std=gnu++20",
            "-O0",
            "-Wno-format",
            "-DANDROID",
            "-DBERBERIS_GUEST_LP64=1",
            *inc,
            *[str(s) for s in tool_srcs],
            "-o",
            str(gen_tool),
        ]
        print("[teto-build] building gen_riscv64_to_x86_64_intrinsics...", flush=True)
        run(cmd)
        run([str(gen_tool), str(intrinsics_h)])


def parse_depfile(dep_path: Path) -> list[Path] | None:
    if not dep_path.exists():
        return None
    text = dep_path.read_text(errors="ignore").replace("\\\n", " ")
    colon = text.find(":")
    if colon < 0:
        return None
    deps = []
    for tok in text[colon + 1 :].split():
        p = Path(tok)
        if not p.exists():
            return None
        deps.append(p)
    return deps


def needs_compile(src: Path, obj: Path, dep: Path, flags_hash: str) -> bool:
    stamp = obj.with_suffix(obj.suffix + ".flags")
    if not obj.exists() or not stamp.exists():
        return True
    if stamp.read_text() != flags_hash:
        return True
    obj_mtime = obj.stat().st_mtime
    if src.stat().st_mtime > obj_mtime:
        return True
    deps = parse_depfile(dep)
    if deps is None:
        return True
    return any(d.stat().st_mtime > obj_mtime for d in deps)


def compile_units(
    compiler: str,
    common_flags: list[str],
    sources: list[tuple[Path, str]],
    obj_dir: Path,
    jobs: int,
) -> list[Path]:
    obj_dir.mkdir(parents=True, exist_ok=True)
    flags_hash = hashlib.sha256("\0".join([compiler, *common_flags]).encode()).hexdigest()[:16]
    tasks: list[tuple[Path, Path, Path, list[str]]] = []
    objs: list[Path] = []
    for src, rel_key in sources:
        obj = obj_dir / (rel_key.replace("/", "__") + ".o")
        dep = obj.with_suffix(".d")
        objs.append(obj)
        if needs_compile(src, obj, dep, flags_hash):
            is_asm = src.suffix in (".S", ".s")
            is_c = src.suffix == ".c"
            cmd = [compiler]
            if not is_asm and not is_c:
                cmd.append("-std=gnu++20")
            elif is_c:
                cmd.append("-std=gnu11")
            cmd.extend(common_flags)
            if is_asm:
                cmd = [c for c in cmd if not c.startswith("-std=")]
            cmd.extend(["-MD", "-MF", str(dep), "-c", str(src), "-o", str(obj)])
            tasks.append((src, obj, dep, cmd))

    if not tasks:
        return objs

    print(f"[teto-build] compiling {len(tasks)}/{len(sources)} units ({obj_dir.name})...", flush=True)
    t0 = time.monotonic()
    failed: list[tuple[Path, str]] = []

    def _run_one(item: tuple[Path, Path, Path, list[str]]) -> tuple[Path, int, str]:
        src, obj, _dep, cmd = item
        p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        if p.returncode == 0:
            obj.with_suffix(obj.suffix + ".flags").write_text(flags_hash)
        return src, p.returncode, p.stdout

    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as ex:
        for src, rc, out in ex.map(_run_one, tasks):
            if rc != 0:
                failed.append((src, out))
                if len(failed) <= 6:
                    print(f"FAIL {src}:\n{out}", file=sys.stderr, flush=True)
    if failed:
        raise SystemExit(f"{len(failed)} compilation unit(s) failed in {obj_dir.name}")
    print(f"[teto-build] compiled {len(tasks)} units in {time.monotonic() - t0:.1f}s", flush=True)
    return objs


def prepare_host_jni_shim(build_dir: Path, ndk: Path) -> Path:
    jni_dir = build_dir / "host_jni_inc"
    jni_dir.mkdir(parents=True, exist_ok=True)
    src = ndk / "toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/include/jni.h"
    dst = jni_dir / "jni.h"
    if dst.is_symlink() or dst.exists():
        dst.unlink()
    dst.symlink_to(src)
    return jni_dir


def common_includes(teto: Path, gen_dir: Path, extra: list[Path]) -> list[str]:
    dirs = [gen_dir, *extra, *[teto / d for d in MODULE_INCLUDES]]
    return [f"-I{d}" for d in dirs]


def build_host_tests(
    teto: Path,
    gen_dir: Path,
    build_dir: Path,
    ndk: Path,
    jobs: int,
    opt_level: str,
    extra_tests: list[Path],
    output_name: str,
    include_intrinsics_init: bool,
) -> Path:
    jni_dir = prepare_host_jni_shim(build_dir, ndk)
    flags = [
        opt_level,
        "-g",
        "-fPIC",
        "-DANDROID",
        "-DBERBERIS_GUEST_LP64=1",
        "-DNATIVE_BRIDGE_GUEST_ARCH_ARM64",
        "-mcx16",
        "-Wall",
        "-Wextra",
        "-Wno-unused-parameter",
        "-Wno-missing-field-initializers",
        "-Wno-sign-compare",
        "-Wno-deprecated-declarations",
        *common_includes(teto, gen_dir, [SHIMS_DIR / "common", SHIMS_DIR / "host", jni_dir]),
    ]
    core_list = list(CORE_SOURCES)
    if include_intrinsics_init:
        core_list.append(ARM64_INTRINSICS_INIT_SOURCE)
    sources: list[tuple[Path, str]] = [
        *[(teto / s, s) for s in core_list],
        (SHIMS_DIR / "src/android_base_shim.cc", "shim/android_base_shim.cc"),
        (SHIMS_DIR / "src/host_log_shim.cc", "shim/host_log_shim.cc"),
    ]
    if not extra_tests:
        sources.extend((teto / s, s) for s in HOST_TEST_SOURCES)
    else:
        for p in extra_tests:
            sources.append((p, f"extra/{p.name}"))

    host_cxx = str(ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin/clang++")
    obj_subdir = f"obj_host_{opt_level.lstrip('-')}"
    objs = compile_units(host_cxx, flags, sources, build_dir / obj_subdir, jobs)

    out_dir = build_dir / "host_bin"
    out_dir.mkdir(parents=True, exist_ok=True)
    out_bin = out_dir / output_name
    if not out_bin.exists() or out_bin.stat().st_mtime < newest_mtime(objs):
        link_cmd = [
            host_cxx,
            "-fuse-ld=lld",
            *[str(o) for o in objs],
            "-L/usr/lib",
            "-lgtest",
            "-lgmock",
            "-lpthread",
            "-ldl",
            "-lm",
            "-o",
            str(out_bin),
        ]
        print(f"[teto-build] linking {out_bin.name}...", flush=True)
        run(link_cmd)

    # Link runtime test data files expected relative to executable dir.
    for rel in [
        "decoder/arm64_test/arm64_decoder_encodings.txt",
        "decoder/arm64_test/arm64_decoder_undefined_baseline.txt",
        "heavy_optimizer/arm64/arm64_tier_coverage.txt",
    ]:
        dst = out_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        if dst.is_symlink() or dst.exists():
            dst.unlink()
        dst.symlink_to(teto / rel)
    return out_bin


def build_android_so(
    teto: Path,
    gen_dir: Path,
    build_dir: Path,
    out_dir: Path,
    ndk: Path,
    jobs: int,
    opt_level: str,
) -> tuple[Path, Path]:
    bin_dir = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin"
    cxx = str(bin_dir / "x86_64-linux-android33-clang++")
    cc = str(bin_dir / "x86_64-linux-android33-clang")
    strip_bin = str(bin_dir / "llvm-strip")

    stubs_dir = build_dir / "android_stubs"
    stubs_dir.mkdir(parents=True, exist_ok=True)
    dl_stub = stubs_dir / "libdl_android.so"
    if not dl_stub.exists() or dl_stub.stat().st_mtime < newest_mtime(
        [SHIMS_DIR / "src/dl_android_stub.c", SHIMS_DIR / "src/dl_android.map"]
    ):
        run(
            [
                cc,
                "-shared",
                "-nostdlib",
                "-Wl,-soname,libdl_android.so",
                f"-Wl,--version-script={SHIMS_DIR / 'src/dl_android.map'}",
                str(SHIMS_DIR / "src/dl_android_stub.c"),
                "-o",
                str(dl_stub),
            ]
        )

    flags = [
        opt_level,
        "-flto=thin",
        "-fPIC",
        "-DANDROID",
        "-DBERBERIS_GUEST_LP64=1",
        "-DNATIVE_BRIDGE_GUEST_ARCH_ARM64",
        "-mcx16",
        "-Wall",
        "-Wextra",
        "-Wno-unused-parameter",
        "-Wno-missing-field-initializers",
        "-Wno-sign-compare",
        "-Wno-deprecated-declarations",
        *common_includes(teto, gen_dir, [SHIMS_DIR / "common", SHIMS_DIR / "android"]),
    ]

    sources: list[tuple[Path, str]] = [
        *[(teto / s, s) for s in CORE_SOURCES],
        (teto / ARM64_INTRINSICS_INIT_SOURCE, ARM64_INTRINSICS_INIT_SOURCE),
        *[(teto / s, s) for s in ANDROID_EXTRA_SOURCES],
        (SHIMS_DIR / "src/android_base_shim.cc", "shim/android_base_shim.cc"),
        (SHIMS_DIR / "src/ziparchive_shim.cc", "shim/ziparchive_shim.cc"),
    ]
    objs_a17 = compile_units(
        cxx, flags, sources, build_dir / f"obj_android_thinlto_{opt_level.lstrip('-')}", jobs
    )

    out_dir.mkdir(parents=True, exist_ok=True)
    a17_so = out_dir / "libberberis_arm64.so"
    a13_so = out_dir / "libberberis_arm64_real.so"

    def make_link_cmd(objs: list[Path]) -> list[str]:
        return [
            cxx,
            "-shared",
            "-flto=thin",
            "-fuse-ld=lld",
            "-Wl,-soname,libberberis_arm64.so",
            "-Wl,-z,now",
            "-Wl,-z,relro",
            "-Wl,-z,max-page-size=16384",
            "-static-libstdc++",
            "-Wl,--exclude-libs,libc++_static.a:libc++abi.a:libz.a",
            *[str(o) for o in objs],
            f"-L{stubs_dir}",
            "-ldl_android",
            "-llog",
            "-landroid",
            "-ldl",
            "-lm",
            "-Wl,-Bstatic",
            "-lz",
            "-Wl,-Bdynamic",
        ]

    if not a17_so.exists() or a17_so.stat().st_mtime < newest_mtime(objs_a17):
        print(f"[teto-build] linking {a17_so} (Android 17)...", flush=True)
        run([*make_link_cmd(objs_a17), "-o", str(a17_so)])
        run([strip_bin, "--strip-unneeded", str(a17_so)])

    # Prebuilt Android 13 proxy libraries were built before reservation_version was inserted
    # ahead of ThreadState::thread (offset 0x350 vs 0x358). Build A13 objects with the
    # legacy ThreadState layout and keep DT_NEEDED: libcxx.so for the prebuilt A13 proxies.
    flags_a13 = [*flags, "-DTETO_A13_LEGACY_THREAD_STATE_ABI"]
    objs_a13 = compile_units(
        cxx, flags_a13, sources, build_dir / f"obj_android_a13_thinlto_{opt_level.lstrip('-')}", jobs
    )

    libcxx_stub_c = stubs_dir / "libcxx_stub.c"
    libcxx_stub_so = stubs_dir / "libcxx.so"
    if not libcxx_stub_so.exists():
        libcxx_stub_c.write_text("void __qp_libcxx_stub_anchor(void) {}\n")
        run(
            [
                cc,
                "-shared",
                "-nostdlib",
                "-Wl,-soname,libcxx.so",
                str(libcxx_stub_c),
                "-o",
                str(libcxx_stub_so),
            ]
        )
    if not a13_so.exists() or a13_so.stat().st_mtime < newest_mtime(objs_a13):
        print(f"[teto-build] linking {a13_so} (Android 13 legacy ThreadState ABI + libcxx.so NEEDED)...", flush=True)
        run([*make_link_cmd(objs_a13), "-Wl,--no-as-needed", str(libcxx_stub_so), "-o", str(a13_so)])
        run([strip_bin, "--strip-unneeded", str(a13_so)])

    return a17_so, a13_so


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--mode",
        choices=["host-tests", "host-torture", "android-so", "all"],
        default="all",
    )
    parser.add_argument("--teto-dir", type=Path, default=Path("/home/kanoyo/Projects/teto"))
    parser.add_argument(
        "--build-dir",
        type=Path,
        default=Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "qemuplay/teto-build",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "qemuplay/teto/local",
    )
    parser.add_argument("--opt", default="-O2")
    parser.add_argument("--extra-src", type=Path, action="append", default=[])
    parser.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 8)
    args = parser.parse_args()

    teto = args.teto_dir.resolve()
    gen_dir = args.build_dir / "gen"
    ndk = find_ndk()

    run_codegen(teto, gen_dir, args.build_dir)

    if args.mode in ("host-tests", "all"):
        bin_path = build_host_tests(
            teto,
            gen_dir,
            args.build_dir,
            ndk,
            args.jobs,
            args.opt,
            [],
            "berberis_arm64_host_tests",
            include_intrinsics_init=False,
        )
        print(f"[teto-build] host tests ready: {bin_path}")

    if args.mode == "host-torture":
        if not args.extra_src:
            raise SystemExit("--mode host-torture requires at least one --extra-src")
        bin_path = build_host_tests(
            teto,
            gen_dir,
            args.build_dir,
            ndk,
            args.jobs,
            args.opt,
            args.extra_src,
            "teto_torture_bench",
            include_intrinsics_init=True,
        )
        print(f"[teto-build] host torture bench ready: {bin_path}")

    if args.mode in ("android-so", "all"):
        a17, a13 = build_android_so(
            teto, gen_dir, args.build_dir, args.out_dir, ndk, args.jobs, args.opt
        )
        print(f"[teto-build] Android .so ready:\n  A17: {a17}\n  A13: {a13}")


if __name__ == "__main__":
    main()
