// SPDX-License-Identifier: LGPL-2.1-or-later
// One local BlueZ controller per Android guest. No listeners or host adapter.
#include <mbedtls/aes.h>
#include <mbedtls/platform_util.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "src/shared/crypto.h"
#include "src/shared/mainloop.h"
#include "emulator/btdev.h"
#include "emulator/vhci.h"

// GKI 6.12 omits the AF_ALG interfaces used by BlueZ's Linux backend.
// btdev owns one context for the lifetime of the controller.
struct bt_crypto {
    mbedtls_aes_context aes;
};

struct bt_crypto *bt_crypto_new(void)
{
    struct bt_crypto *ctx = malloc(sizeof(*ctx));
    if (ctx)
        mbedtls_aes_init(&ctx->aes);
    return ctx;
}

void bt_crypto_unref(struct bt_crypto *ctx)
{
    if (ctx) {
        mbedtls_aes_free(&ctx->aes);
        free(ctx);
    }
}

bool bt_crypto_random_bytes(struct bt_crypto *ctx, void *buf, uint8_t count)
{
    return ctx && getentropy(buf, count) == 0;
}

// Bluetooth HCI passes both the AES key and block least significant byte first.
bool bt_crypto_e(struct bt_crypto *ctx, const uint8_t key[16],
                 const uint8_t plain[16], uint8_t encrypted[16])
{
    if (!ctx)
        return false;
    uint8_t aes_key[16], in[16], out[16];
    for (int i = 0; i < 16; ++i) {
        aes_key[i] = key[15 - i];
        in[i] = plain[15 - i];
    }
    int err = mbedtls_aes_setkey_enc(&ctx->aes, aes_key, 128);
    mbedtls_platform_zeroize(aes_key, sizeof(aes_key));
    if (err || mbedtls_aes_crypt_ecb(&ctx->aes, MBEDTLS_AES_ENCRYPT, in, out))
        return false;
    for (int i = 0; i < 16; ++i)
        encrypted[i] = out[15 - i];
    return true;
}

bool bt_crypto_ah(struct bt_crypto *ctx, const uint8_t key[16],
                  const uint8_t r[3], uint8_t hash[3])
{
    uint8_t padded[16] = {r[0], r[1], r[2]}, out[16];
    if (!bt_crypto_e(ctx, key, padded, out))
        return false;
    memcpy(hash, out, 3);
    return true;
}

int main(void)
{
    mainloop_init();
    struct vhci *controller = vhci_open(BTDEV_TYPE_BREDRLE50);
    if (!controller) {
        perror("vhci_open");
        return 1;
    }
    // BlueZ 5.88 advertises four unimplemented periodic advertiser list
    // commands (0x2047..0x204a). Android expects Command Complete for these.
    btdev_get_commands(vhci_get_btdev(controller))[38] &= ~0x78;
    int status = mainloop_run();
    vhci_close(controller);
    return status;
}
