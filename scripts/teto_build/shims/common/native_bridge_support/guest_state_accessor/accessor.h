#ifndef NATIVE_BRIDGE_SUPPORT_GUEST_STATE_ACCESSOR_ACCESSOR_H_
#define NATIVE_BRIDGE_SUPPORT_GUEST_STATE_ACCESSOR_ACCESSOR_H_

#include <stddef.h>
#include <stdint.h>

#define NATIVE_BRIDGE_GUEST_STATE_SIGNATURE 0x5349524542524542ULL

enum {
  NATIVE_BRIDGE_ARCH_NONE = 0,
  NATIVE_BRIDGE_ARCH_ARM = 1,
  NATIVE_BRIDGE_ARCH_ARM64 = 2,
  NATIVE_BRIDGE_ARCH_MIPS = 3,
  NATIVE_BRIDGE_ARCH_MIPS64 = 4,
  NATIVE_BRIDGE_ARCH_X86 = 5,
  NATIVE_BRIDGE_ARCH_X86_64 = 6,
  NATIVE_BRIDGE_ARCH_RISCV64 = 7,
};

enum {
  NATIVE_BRIDGE_GUEST_STATE_ACCESSOR_ERROR_UNSUPPORTED_ARCH = -1,
  NATIVE_BRIDGE_GUEST_STATE_ACCESSOR_ERROR_INVALID_STATE = -11,
};

struct NativeBridgeGuestStateHeader {
  uint64_t signature;
  uint32_t native_bridge_host_arch;
  uint32_t native_bridge_guest_arch;
  const void* guest_state_data;
  size_t guest_state_data_size;
};

struct NativeBridgeGuestRegsArm64 {
  uint64_t x[31];
  uint64_t sp;
  uint64_t ip;
  alignas(16) __uint128_t v[32];
};

struct NativeBridgeGuestRegs {
  uint64_t guest_arch;
  alignas(16) union {
    NativeBridgeGuestRegsArm64 regs_arm64;
  };
};

static_assert(__builtin_offsetof(NativeBridgeGuestRegs, regs_arm64.x) == 0x10, "x offset mismatch");
static_assert(__builtin_offsetof(NativeBridgeGuestRegs, regs_arm64.sp) == 0x108, "sp offset mismatch");
static_assert(__builtin_offsetof(NativeBridgeGuestRegs, regs_arm64.ip) == 0x110, "ip offset mismatch");
static_assert(__builtin_offsetof(NativeBridgeGuestRegs, regs_arm64.v) == 0x120, "v offset mismatch");

#ifdef __cplusplus
extern "C" {
#endif
int LoadGuestStateRegisters(const void* guest_state_data,
                            size_t guest_state_data_size,
                            NativeBridgeGuestRegs* guest_regs);
#ifdef __cplusplus
}
#endif

#endif  // NATIVE_BRIDGE_SUPPORT_GUEST_STATE_ACCESSOR_ACCESSOR_H_
