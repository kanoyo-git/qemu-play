#ifndef NATIVE_BRIDGE_SUPPORT_LINKER_STATIC_TLS_CONFIG_H_
#define NATIVE_BRIDGE_SUPPORT_LINKER_STATIC_TLS_CONFIG_H_

#include <stddef.h>

struct NativeBridgeStaticTlsConfig {
  size_t size;
  size_t tpoff;
  const void* init_img;
  int tls_slot_thread_id;
  int tls_slot_bionic_tls;
};

static_assert(sizeof(NativeBridgeStaticTlsConfig) == 32, "NativeBridgeStaticTlsConfig ABI mismatch");

#endif  // NATIVE_BRIDGE_SUPPORT_LINKER_STATIC_TLS_CONFIG_H_
