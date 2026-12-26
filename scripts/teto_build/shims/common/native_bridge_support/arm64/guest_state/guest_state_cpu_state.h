#ifndef NATIVE_BRIDGE_SUPPORT_ARM64_GUEST_STATE_GUEST_STATE_CPU_STATE_H_
#define NATIVE_BRIDGE_SUPPORT_ARM64_GUEST_STATE_GUEST_STATE_CPU_STATE_H_

#include <cstdint>

namespace berberis {

using Reservation = __uint128_t;

// Layout verified against AOSP native_bridge_support & prebuilt libberberis_arm64.so.
struct CPUState {
  uint64_t x[31];
  uint16_t flags;
  uint32_t cached_fpcr;
  uint32_t emulated_fpsr;
  uint64_t sp;
  __uint128_t v[32];
  uint64_t insn_addr;
  uint64_t reservation_address;
  Reservation reservation_value;

  enum FlagMask {
    kFlagOverflow = 1 << 0,
    kFlagCarry = 1 << 8,
    kFlagZero = 1 << 14,
    kFlagNegative = 1 << 15,
  };
};

static_assert(sizeof(CPUState) == 0x330, "CPUState ABI size mismatch");
static_assert(__builtin_offsetof(CPUState, flags) == 0x0f8, "CPUState::flags offset mismatch");
static_assert(__builtin_offsetof(CPUState, sp) == 0x108, "CPUState::sp offset mismatch");
static_assert(__builtin_offsetof(CPUState, v) == 0x110, "CPUState::v offset mismatch");
static_assert(__builtin_offsetof(CPUState, insn_addr) == 0x310, "CPUState::insn_addr offset mismatch");

}  // namespace berberis

#endif  // NATIVE_BRIDGE_SUPPORT_ARM64_GUEST_STATE_GUEST_STATE_CPU_STATE_H_
