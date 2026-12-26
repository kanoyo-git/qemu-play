#include <stddef.h>
#include <stdint.h>

extern int open(const char *path, int flags, ...);
extern long read(int fd, void *buf, size_t count);
extern int close(int fd);
extern uint32_t getuid(void);
extern void *memcpy(void *dst, const void *src, size_t n);
extern void *memset(void *dst, int c, size_t n);
extern size_t strlen(const char *s);
extern int strcmp(const char *a, const char *b);
extern int strncmp(const char *a, const char *b, size_t n);
extern void *dlopen(const char *filename, int flags);
extern void *dlsym(void *handle, const char *symbol);
extern int dlclose(void *handle);

#define QP_O_RDONLY 0
#if defined(__x86_64__) || defined(__aarch64__)
#define QP_RTLD_NOW_LOCAL 0x2
#else
/* 32-bit Android Bionic: RTLD_NOW == 0, RTLD_LOCAL == 0 (0x2 is RTLD_GLOBAL). */
#define QP_RTLD_NOW_LOCAL 0x0
#endif

#if defined(__x86_64__)
#define QP_VK_BACKEND "/vendor/lib64/hw/.vk_backend.so"
#define QP_GPU_CONF_VENDOR "/vendor/lib64/hw/.vk_profile.conf"
#else
#define QP_VK_BACKEND "/vendor/lib/hw/.vk_backend.so"
#define QP_GPU_CONF_VENDOR "/vendor/lib/hw/.vk_profile.conf"
#endif

#define QP_GPU_CONF "/data/local/tmp/qp_gpu_profile.conf"

typedef struct hw_module_t {
    uint32_t tag;
    uint16_t module_api_version;
    uint16_t hal_api_version;
    const char *id;
    const char *name;
    const char *author;
    struct hw_module_methods_t *methods;
    void *dso;
#if defined(__LP64__)
    uint64_t reserved[32 - 7];
#else
    uint32_t reserved[32 - 7];
#endif
} hw_module_t;

typedef struct hw_device_t {
    uint32_t tag;
    uint32_t version;
    hw_module_t *module;
#if defined(__LP64__)
    uint64_t reserved[12];
#else
    uint32_t reserved[12];
#endif
    int (*close)(struct hw_device_t *device);
} hw_device_t;

typedef struct hw_module_methods_t {
    int (*open)(const hw_module_t *module, const char *id, hw_device_t **device);
} hw_module_methods_t;

typedef void (*pfn_vk_void)(void);
typedef pfn_vk_void (*pfn_icd_gipa)(void *instance, const char *name);
typedef int32_t (*pfn_icd_neg)(uint32_t *supported_version);
typedef void (*pfn_get_props)(void *phys_dev, void *props);
typedef void (*pfn_get_props2)(void *phys_dev, void *props2);

static void *g_vk_handle = NULL;
static pfn_icd_gipa g_real_gipa = NULL;
static pfn_icd_neg g_real_neg = NULL;
static pfn_get_props g_real_get_props = NULL;
static pfn_get_props2 g_real_get_props2 = NULL;
static pfn_get_props2 g_real_get_props2_khr = NULL;
static hw_module_t *g_real_hmi = NULL;

static volatile int g_init_lock = 0;
static int g_conf_loaded = 0;
static char g_device_name[256] = "Adreno (TM) 660";
static uint32_t g_vendor_id = 0x5143;
static uint32_t g_device_id = 0x06060001;

static void qp_lock_acquire(void) {
    while (__atomic_exchange_n(&g_init_lock, 1, __ATOMIC_ACQUIRE) != 0) {
#if defined(__x86_64__) || defined(__i386__)
        __builtin_ia32_pause();
#endif
    }
}

static void qp_lock_release(void) {
    __atomic_store_n(&g_init_lock, 0, __ATOMIC_RELEASE);
}

static uint32_t qp_parse_u32(const char *s) {
    uint32_t val = 0;
    if (!s) {
        return 0;
    }
    if (s[0] == '0' && (s[1] == 'x' || s[1] == 'X')) {
        s += 2;
        while (*s) {
            char c = *s++;
            uint32_t d;
            if (c >= '0' && c <= '9') d = (uint32_t)(c - '0');
            else if (c >= 'a' && c <= 'f') d = (uint32_t)(c - 'a' + 10);
            else if (c >= 'A' && c <= 'F') d = (uint32_t)(c - 'A' + 10);
            else break;
            val = (val << 4) | d;
        }
        return val;
    }
    while (*s >= '0' && *s <= '9') {
        val = val * 10 + (uint32_t)(*s - '0');
        ++s;
    }
    return val;
}

static void qp_copy_cstr(char *dst, size_t cap, const char *src) {
    size_t i = 0;
    while (src[i] != '\0' && src[i] != '\n' && src[i] != '\r' && i + 1 < cap) {
        dst[i] = src[i];
        ++i;
    }
    dst[i] = '\0';
}

static void qp_read_conf_into(char *dev_name, size_t dev_name_cap,
                              uint32_t *vendor_id, uint32_t *device_id) {
    int fd = open(QP_GPU_CONF_VENDOR, QP_O_RDONLY);
    if (fd < 0) {
        fd = open(QP_GPU_CONF, QP_O_RDONLY);
    }
    if (fd < 0) {
        return;
    }
    char buf[1024];
    long n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) {
        return;
    }
    buf[n] = '\0';
    char *p = buf;
    while (*p) {
        char *eol = p;
        while (*eol && *eol != '\n') ++eol;
        char saved = *eol;
        *eol = '\0';
        if (strncmp(p, "VK_DEVICE_NAME=", 15) == 0 && p[15] != '\0') {
            qp_copy_cstr(dev_name, dev_name_cap, p + 15);
        } else if (strncmp(p, "VK_VENDOR_ID=", 13) == 0 && p[13] != '\0') {
            uint32_t v = qp_parse_u32(p + 13);
            if (v != 0) *vendor_id = v;
        } else if (strncmp(p, "VK_DEVICE_ID=", 13) == 0 && p[13] != '\0') {
            uint32_t v = qp_parse_u32(p + 13);
            if (v != 0) *device_id = v;
        }
        *eol = saved;
        if (!saved) break;
        p = eol + 1;
    }
}

static void qp_load_conf(void) {
    if (__atomic_load_n(&g_conf_loaded, __ATOMIC_ACQUIRE)) {
        return;
    }
    char local_name[256];
    memcpy(local_name, "Adreno (TM) 660", 16);
    uint32_t local_vendor = 0x5143;
    uint32_t local_device = 0x06060001;
    qp_read_conf_into(local_name, sizeof(local_name), &local_vendor, &local_device);

    qp_lock_acquire();
    if (!__atomic_load_n(&g_conf_loaded, __ATOMIC_RELAXED)) {
        qp_copy_cstr(g_device_name, sizeof(g_device_name), local_name);
        g_vendor_id = local_vendor;
        g_device_id = local_device;
        __atomic_store_n(&g_conf_loaded, 1, __ATOMIC_RELEASE);
    }
    qp_lock_release();
}

static int qp_ensure_backend(void) {
    if (__atomic_load_n(&g_vk_handle, __ATOMIC_ACQUIRE) != NULL) {
        return 1;
    }
    qp_load_conf();
    void *handle = dlopen(QP_VK_BACKEND, QP_RTLD_NOW_LOCAL);
    if (!handle) {
        return 0;
    }
    pfn_icd_gipa real_gipa = (pfn_icd_gipa)dlsym(handle, "vk_icdGetInstanceProcAddr");
    pfn_icd_neg real_neg = (pfn_icd_neg)dlsym(handle, "vk_icdNegotiateLoaderICDInterfaceVersion");
    hw_module_t *real_hmi = (hw_module_t *)dlsym(handle, "HMI");

    int won = 0;
    qp_lock_acquire();
    if (__atomic_load_n(&g_vk_handle, __ATOMIC_RELAXED) == NULL) {
        __atomic_store_n(&g_real_gipa, real_gipa, __ATOMIC_RELEASE);
        __atomic_store_n(&g_real_neg, real_neg, __ATOMIC_RELEASE);
        __atomic_store_n(&g_real_hmi, real_hmi, __ATOMIC_RELEASE);
        __atomic_store_n(&g_vk_handle, handle, __ATOMIC_RELEASE);
        won = 1;
    }
    qp_lock_release();
    if (!won) {
        dlclose(handle);
    }
    return 1;
}

/* VkPhysicalDeviceProperties layout (Vulkan spec 1.0-1.3, identical on 32/64-bit):
 *   offset  0: uint32_t apiVersion
 *   offset  4: uint32_t driverVersion
 *   offset  8: uint32_t vendorID
 *   offset 12: uint32_t deviceID
 *   offset 16: uint32_t deviceType
 *   offset 20: char     deviceName[256]
 */
static void qp_patch_props(uint8_t *props) {
    if (!props || getuid() < 10000) {
        return;
    }
    qp_load_conf();
    uint32_t dev_type = 1; /* VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU */
    memcpy(props + 8, &g_vendor_id, sizeof(uint32_t));
    memcpy(props + 12, &g_device_id, sizeof(uint32_t));
    memcpy(props + 16, &dev_type, sizeof(uint32_t));
    memset(props + 20, 0, 256);
    size_t len = strlen(g_device_name);
    if (len > 255) len = 255;
    memcpy(props + 20, g_device_name, len);
}

typedef struct qp_vk_struct_hdr {
    uint32_t sType;
    void *pNext;
} qp_vk_struct_hdr;

static void qp_patch_driver_fields(uint8_t *base) {
    uint32_t driver_id = 8; /* VK_DRIVER_ID_QUALCOMM_PROPRIETARY */
    static const char drv_name[] = "Qualcomm Technologies Inc. Adreno Vulkan Driver";
    static const char drv_info[] = "512.615.0";
    memcpy(base, &driver_id, sizeof(uint32_t));
    memset(base + 4, 0, 256);
    memcpy(base + 4, drv_name, sizeof(drv_name) - 1);
    memset(base + 260, 0, 256);
    memcpy(base + 260, drv_info, sizeof(drv_info) - 1);
}

static void qp_patch_props2_pnext(void *props2) {
    if (!props2 || getuid() < 10000) {
        return;
    }
    const size_t driver_off = (sizeof(void *) == 8) ? 16 : 8;
    qp_vk_struct_hdr *cur = (qp_vk_struct_hdr *)((qp_vk_struct_hdr *)props2)->pNext;
    for (int depth = 0; cur && depth < 64; ++depth) {
        /* VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES = 1000196000
         * VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES = 52 */
        if (cur->sType == 1000196000u || cur->sType == 52u) {
            qp_patch_driver_fields(((uint8_t *)cur) + driver_off);
        }
        cur = (qp_vk_struct_hdr *)cur->pNext;
    }
}

static void qp_wrap_get_props(void *phys_dev, void *props) {
    pfn_get_props fn = __atomic_load_n(&g_real_get_props, __ATOMIC_ACQUIRE);
    if (fn) {
        fn(phys_dev, props);
        qp_patch_props((uint8_t *)props);
    }
}

static void qp_wrap_get_props2(void *phys_dev, void *props2) {
    pfn_get_props2 fn = __atomic_load_n(&g_real_get_props2, __ATOMIC_ACQUIRE);
    if (fn) {
        fn(phys_dev, props2);
        if (props2) {
            /* VkPhysicalDeviceProperties2: sType(4) + pad(4) + pNext(ptr) + properties */
            size_t off = (sizeof(void *) == 8) ? 16 : 8;
            qp_patch_props(((uint8_t *)props2) + off);
            qp_patch_props2_pnext(props2);
        }
    }
}

static void qp_wrap_get_props2_khr(void *phys_dev, void *props2) {
    pfn_get_props2 fn = __atomic_load_n(&g_real_get_props2_khr, __ATOMIC_ACQUIRE);
    if (fn) {
        fn(phys_dev, props2);
        if (props2) {
            size_t off = (sizeof(void *) == 8) ? 16 : 8;
            qp_patch_props(((uint8_t *)props2) + off);
            qp_patch_props2_pnext(props2);
        }
    }
}

__attribute__((visibility("default")))
int32_t vk_icdNegotiateLoaderICDInterfaceVersion(uint32_t *supported_version) {
    if (!qp_ensure_backend()) {
        return -3; /* VK_ERROR_INITIALIZATION_FAILED */
    }
    pfn_icd_neg fn = __atomic_load_n(&g_real_neg, __ATOMIC_ACQUIRE);
    if (!fn) {
        return -3;
    }
    return fn(supported_version);
}

__attribute__((visibility("default")))
pfn_vk_void vk_icdGetInstanceProcAddr(void *instance, const char *name) {
    if (!qp_ensure_backend()) {
        return NULL;
    }
    pfn_icd_gipa gipa = __atomic_load_n(&g_real_gipa, __ATOMIC_ACQUIRE);
    if (!gipa) {
        return NULL;
    }
    if (name && strcmp(name, "vkGetInstanceProcAddr") == 0) {
        return (pfn_vk_void)vk_icdGetInstanceProcAddr;
    }
    pfn_vk_void real_fn = gipa(instance, name);
    if (!real_fn || !name) {
        return real_fn;
    }
    if (strcmp(name, "vkGetPhysicalDeviceProperties") == 0) {
        __atomic_store_n(&g_real_get_props, (pfn_get_props)real_fn, __ATOMIC_RELEASE);
        return (pfn_vk_void)qp_wrap_get_props;
    }
    if (strcmp(name, "vkGetPhysicalDeviceProperties2") == 0) {
        __atomic_store_n(&g_real_get_props2, (pfn_get_props2)real_fn, __ATOMIC_RELEASE);
        return (pfn_vk_void)qp_wrap_get_props2;
    }
    if (strcmp(name, "vkGetPhysicalDeviceProperties2KHR") == 0) {
        __atomic_store_n(&g_real_get_props2_khr, (pfn_get_props2)real_fn, __ATOMIC_RELEASE);
        return (pfn_vk_void)qp_wrap_get_props2_khr;
    }
    return real_fn;
}

/* Android HAL hwvulkan_device_t extends hw_device_t with EnumerateInstanceExtensionProperties,
 * CreateInstance, and GetInstanceProcAddr right after hw_device_t. */
typedef struct qp_hwvulkan_device_t {
    hw_device_t common;
    int (*EnumerateInstanceExtensionProperties)(const char *layer, uint32_t *count, void *props);
    int (*CreateInstance)(const void *ci, const void *alloc, void **inst);
    pfn_icd_gipa GetInstanceProcAddr;
} qp_hwvulkan_device_t;

#define QP_MAX_HAL_DEVS 8
typedef struct qp_wrapped_dev_t {
    qp_hwvulkan_device_t wrapper;
    qp_hwvulkan_device_t *real_dev;
    int in_use;
} qp_wrapped_dev_t;

static qp_wrapped_dev_t g_dev_pool[QP_MAX_HAL_DEVS];

static qp_wrapped_dev_t *qp_find_dev_slot(hw_device_t *dev) {
    for (int i = 0; i < QP_MAX_HAL_DEVS; ++i) {
        if (&g_dev_pool[i].wrapper.common == dev) {
            return &g_dev_pool[i];
        }
    }
    return NULL;
}

static int qp_wrap_dev_close(hw_device_t *dev) {
    qp_hwvulkan_device_t *real_dev = NULL;
    qp_lock_acquire();
    qp_wrapped_dev_t *slot = qp_find_dev_slot(dev);
    if (slot) {
        real_dev = slot->real_dev;
        slot->real_dev = NULL;
        slot->in_use = 0;
    }
    qp_lock_release();
    if (real_dev && real_dev->common.close) {
        return real_dev->common.close(&real_dev->common);
    }
    return 0;
}

static int qp_wrap_enum_ext(const char *layer, uint32_t *count, void *props) {
    qp_hwvulkan_device_t *real_dev = NULL;
    qp_lock_acquire();
    for (int i = 0; i < QP_MAX_HAL_DEVS; ++i) {
        if (g_dev_pool[i].in_use && g_dev_pool[i].real_dev) {
            real_dev = g_dev_pool[i].real_dev;
            break;
        }
    }
    qp_lock_release();
    if (real_dev && real_dev->EnumerateInstanceExtensionProperties) {
        return real_dev->EnumerateInstanceExtensionProperties(layer, count, props);
    }
    return -3;
}

static int qp_wrap_create_inst(const void *ci, const void *alloc, void **inst) {
    qp_hwvulkan_device_t *real_dev = NULL;
    qp_lock_acquire();
    for (int i = 0; i < QP_MAX_HAL_DEVS; ++i) {
        if (g_dev_pool[i].in_use && g_dev_pool[i].real_dev) {
            real_dev = g_dev_pool[i].real_dev;
            break;
        }
    }
    qp_lock_release();
    if (real_dev && real_dev->CreateInstance) {
        return real_dev->CreateInstance(ci, alloc, inst);
    }
    return -3;
}

static pfn_vk_void qp_wrap_hal_gipa(void *instance, const char *name) {
    if (__atomic_load_n(&g_real_gipa, __ATOMIC_ACQUIRE) != NULL) {
        return vk_icdGetInstanceProcAddr(instance, name);
    }
    qp_hwvulkan_device_t *real_dev = NULL;
    qp_lock_acquire();
    for (int i = 0; i < QP_MAX_HAL_DEVS; ++i) {
        if (g_dev_pool[i].in_use && g_dev_pool[i].real_dev) {
            real_dev = g_dev_pool[i].real_dev;
            break;
        }
    }
    qp_lock_release();
    if (real_dev && real_dev->GetInstanceProcAddr) {
        __atomic_store_n(&g_real_gipa, real_dev->GetInstanceProcAddr, __ATOMIC_RELEASE);
    }
    return vk_icdGetInstanceProcAddr(instance, name);
}

static int qp_hal_open(const hw_module_t *module, const char *id, hw_device_t **device) {
    (void)module;
    if (!qp_ensure_backend()) {
        return -1;
    }
    hw_module_t *real_hmi = __atomic_load_n(&g_real_hmi, __ATOMIC_ACQUIRE);
    if (!real_hmi || !real_hmi->methods || !real_hmi->methods->open) {
        return -1;
    }
    hw_device_t *real_dev = NULL;
    int rc = real_hmi->methods->open(real_hmi, id, &real_dev);
    if (rc != 0 || !real_dev) {
        return rc;
    }
    qp_wrapped_dev_t *slot = NULL;
    qp_lock_acquire();
    for (int i = 0; i < QP_MAX_HAL_DEVS; ++i) {
        if (!g_dev_pool[i].in_use) {
            slot = &g_dev_pool[i];
            slot->in_use = 1;
            slot->real_dev = (qp_hwvulkan_device_t *)real_dev;
            if (slot->real_dev->GetInstanceProcAddr) {
                __atomic_store_n(&g_real_gipa, slot->real_dev->GetInstanceProcAddr, __ATOMIC_RELEASE);
            }
            memcpy(&slot->wrapper, slot->real_dev, sizeof(slot->wrapper));
            slot->wrapper.common.close = qp_wrap_dev_close;
            slot->wrapper.EnumerateInstanceExtensionProperties = qp_wrap_enum_ext;
            slot->wrapper.CreateInstance = qp_wrap_create_inst;
            slot->wrapper.GetInstanceProcAddr = qp_wrap_hal_gipa;
            break;
        }
    }
    qp_lock_release();
    if (!slot) {
        if (real_dev->close) {
            real_dev->close(real_dev);
        }
        return -12;
    }
    *device = &slot->wrapper.common;
    return 0;
}

static hw_module_methods_t g_hal_methods = {
    .open = qp_hal_open,
};

/* HARDWARE_MODULE_TAG = ('H'<<24 | 'W'<<16 | 'M'<<8 | 'T') = 0x48574d54 */
__attribute__((visibility("default")))
hw_module_t HMI = {
    .tag = 0x48574d54,
    .module_api_version = 1,
    .hal_api_version = 0,
    .id = "vulkan",
    .name = "Adreno Vulkan HAL",
    .author = "Qualcomm",
    .methods = &g_hal_methods,
};
