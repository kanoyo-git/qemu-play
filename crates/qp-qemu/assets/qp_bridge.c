#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

extern int open(const char *path, int flags, ...);
extern long read(int fd, void *buf, size_t count);
extern int close(int fd);
extern int setenv(const char *name, const char *value, int overwrite);
extern int *__errno(void);
#define QP_EINTR 4
extern void *memcpy(void *dst, const void *src, size_t n);
extern void *memset(void *dst, int c, size_t n);
extern size_t strlen(const char *s);
extern int strcmp(const char *a, const char *b);
extern int strncmp(const char *a, const char *b, size_t n);
extern char *strchr(const char *s, int c);
extern void *dlopen(const char *filename, int flags);
extern int dlclose(void *handle);
extern const char *dlerror(void);
extern void *dlsym(void *handle, const char *symbol);
extern int __android_log_print(int prio, const char *tag, const char *fmt, ...);

#define QP_O_RDONLY 0
#define QP_RTLD_NOW_GLOBAL 0x102
#define QP_LOG_INFO 4
#define QP_LOG_ERROR 6

#define QP_LIB_TETO "/system/lib64/libberberis_arm64.so"
#define QP_LIB_NDK "/system/lib64/libndk_translation_iso.so"
#define QP_RULES_PATH "/data/local/tmp/qp_bridge_rules.conf"

typedef struct NativeBridgeRuntimeValues {
    const char *os_arch;
    const char *cpu_abi;
    const char *cpu_abi2;
    const char *const *supported_abis;
    int32_t abi_count;
} NativeBridgeRuntimeValues;

_Static_assert(sizeof(NativeBridgeRuntimeValues) == 40,
               "NativeBridgeRuntimeValues ABI size must be 40 bytes");

typedef struct NativeBridgeCallbacks {
    uint32_t version;
    bool (*initialize)(const void *runtime_cbs, const char *private_dir,
                       const char *instruction_set);
    void *(*loadLibrary)(const char *libpath, int flag);
    void *(*getTrampoline)(void *handle, const char *name, const char *shorty,
                           uint32_t len);
    bool (*isSupported)(const char *libpath);
    const NativeBridgeRuntimeValues *(*getAppEnv)(const char *instruction_set);
    bool (*isCompatibleWith)(uint32_t bridge_version);
    void *(*getSignalHandler)(int signal);
    int (*unloadLibrary)(void *handle);
    const char *(*getError)(void);
    bool (*isPathSupported)(const char *library_path);
    bool (*initAnonymousNamespace)(const char *public_ns_sonames,
                                   const char *anon_ns_library_path);
    void *(*createNamespace)(const char *name, const char *ld_library_path,
                             const char *default_library_path, uint64_t type,
                             const char *permitted_when_isolated_path,
                             void *parent_ns);
    bool (*linkNamespaces)(void *from, void *to, const char *shared_libs_sonames);
    void *(*loadLibraryExt)(const char *libpath, int flag, void *ns);
    void *(*getExportedNamespace)(const char *name);
    void (*preZygoteFork)(void);
    void *(*getTrampolineWithJNICallType)(void *handle, const char *name,
                                          const char *shorty, uint32_t len,
                                          uint32_t jni_call_type);
    void *(*getTrampolineForFunctionPointer)(const void *method,
                                             const char *shorty, uint32_t len,
                                             uint32_t jni_call_type);
    bool (*isNativeBridgeFunctionPointer)(const void *method);
    void *reserved_v7_v8;
} NativeBridgeCallbacks;

_Static_assert(sizeof(NativeBridgeCallbacks) == 168,
               "NativeBridgeCallbacks ABI size must be 168 bytes");

static const char *const k_arm64_abis[] = {"arm64-v8a"};
static const NativeBridgeRuntimeValues k_arm64_env = {
    .os_arch = "aarch64",
    .cpu_abi = "arm64-v8a",
    .cpu_abi2 = "",
    .supported_abis = k_arm64_abis,
    .abi_count = 1,
};

static const char *g_error = "qp_bridge not initialized";
static void *g_backend_handle = NULL;

extern NativeBridgeCallbacks NativeBridgeItf;

static bool qp_contains(const char *hay, const char *needle) {
    if (!hay || !needle) {
        return false;
    }
    size_t nlen = strlen(needle);
    if (nlen == 0) {
        return true;
    }
    for (const char *p = hay; *p != '\0'; ++p) {
        if (strncmp(p, needle, nlen) == 0) {
            return true;
        }
    }
    return false;
}

static bool qp_is_supported(const char *libpath) {
    (void)libpath;
    return true;
}

static const NativeBridgeRuntimeValues *qp_get_app_env(const char *instruction_set) {
    if (instruction_set && strcmp(instruction_set, "arm64") == 0) {
        return &k_arm64_env;
    }
    return NULL;
}

static bool qp_is_compatible_with(uint32_t bridge_version) {
    return bridge_version >= 1 && bridge_version <= 8;
}

static void *qp_get_signal_handler(int signal) {
    (void)signal;
    return NULL;
}

static int qp_unload_library(void *handle) {
    (void)handle;
    return -1;
}

static const char *qp_get_error(void) {
    return g_error;
}

static bool qp_is_path_supported(const char *library_path) {
    if (!library_path || library_path[0] == '\0') {
        return true;
    }
    if (qp_contains(library_path, "arm64")) {
        return true;
    }
    if (qp_contains(library_path, "x86") || qp_contains(library_path, "armeabi")) {
        return false;
    }
    return true;
}

static bool qp_init_anon_ns(const char *public_ns_sonames,
                            const char *anon_ns_library_path) {
    (void)public_ns_sonames;
    (void)anon_ns_library_path;
    return false;
}

static void *qp_create_ns(const char *name, const char *ld_library_path,
                          const char *default_library_path, uint64_t type,
                          const char *permitted_when_isolated_path,
                          void *parent_ns) {
    (void)name;
    (void)ld_library_path;
    (void)default_library_path;
    (void)type;
    (void)permitted_when_isolated_path;
    (void)parent_ns;
    return NULL;
}

static bool qp_link_ns(void *from, void *to, const char *shared_libs_sonames) {
    (void)from;
    (void)to;
    (void)shared_libs_sonames;
    return false;
}

static void *qp_load_library_ext(const char *libpath, int flag, void *ns) {
    (void)libpath;
    (void)flag;
    (void)ns;
    return NULL;
}

static void *qp_get_exported_ns(const char *name) {
    (void)name;
    return NULL;
}

static void qp_pre_zygote_fork(void) {
    /* Intentionally keep both ARM64 backends unloaded before fork. */
}

static bool qp_is_nb_func_ptr(const void *method) {
    (void)method;
    return false;
}

static size_t qp_copy_token(char *dst, size_t dst_cap, const char *src, char stop) {
    size_t i = 0;
    while (src[i] != '\0' && src[i] != stop && i + 1 < dst_cap) {
        dst[i] = src[i];
        ++i;
    }
    dst[i] = '\0';
    return i;
}

static bool qp_extract_pkg_from_dir(const char *dir, char *out, size_t out_cap) {
    if (!dir || out_cap < 2) {
        return false;
    }
    const char *pkg_start = NULL;
    if (strncmp(dir, "/data/user/", 11) == 0) {
        const char *slash = strchr(dir + 11, '/');
        if (slash && slash[1] != '\0') {
            pkg_start = slash + 1;
        }
    } else if (strncmp(dir, "/data/user_de/", 14) == 0) {
        const char *slash = strchr(dir + 14, '/');
        if (slash && slash[1] != '\0') {
            pkg_start = slash + 1;
        }
    } else if (strncmp(dir, "/data/data/", 11) == 0) {
        pkg_start = dir + 11;
    }
    if (!pkg_start || pkg_start[0] == '\0') {
        return false;
    }
    return qp_copy_token(out, out_cap, pkg_start, '/') > 0;
}

static bool qp_extract_pkg_from_cmdline(char *out, size_t out_cap) {
    int fd = open("/proc/self/cmdline", QP_O_RDONLY);
    if (fd < 0) {
        return false;
    }
    char buf[256];
    long n = read(fd, buf, sizeof(buf) - 1);
    close(fd);
    if (n <= 0) {
        return false;
    }
    buf[n] = '\0';
    return qp_copy_token(out, out_cap, buf, ':') > 0;
}

static bool qp_read_rules(const char *pkg, char *mode_out, size_t mode_cap) {
    if (mode_cap < 5) {
        return false;
    }
    mode_out[0] = 't';
    mode_out[1] = 'e';
    mode_out[2] = 't';
    mode_out[3] = 'o';
    mode_out[4] = '\0';

    int fd = open(QP_RULES_PATH, QP_O_RDONLY);
    if (fd < 0) {
        return false;
    }
    char buf[16384];
    long total = 0;
    while (total < (long)sizeof(buf) - 1) {
        long r = read(fd, buf + total, (sizeof(buf) - 1) - (size_t)total);
        if (r < 0 && *__errno() == QP_EINTR) {
            continue;
        }
        if (r <= 0) {
            break;
        }
        total += r;
    }
    close(fd);
    buf[total] = '\0';

    char default_mode[16];
    memcpy(default_mode, "teto", 5);
    bool matched_pkg = false;

    char *cursor = buf;
    while (*cursor != '\0') {
        char *line = cursor;
        while (*cursor != '\0' && *cursor != '\n' && *cursor != '\r') {
            ++cursor;
        }
        if (*cursor != '\0') {
            *cursor = '\0';
            ++cursor;
            while (*cursor == '\n' || *cursor == '\r') {
                ++cursor;
            }
        }
        if (line[0] == '\0' || line[0] == '#') {
            continue;
        }
        char *eq = strchr(line, '=');
        if (!eq) {
            continue;
        }
        *eq = '\0';
        const char *key = line;
        const char *val = eq + 1;
        if (strcmp(val, "teto") != 0 && strcmp(val, "ndk") != 0) {
            continue;
        }
        if (strcmp(key, "default64") == 0) {
            qp_copy_token(default_mode, sizeof(default_mode), val, '\0');
        } else if (pkg[0] != '\0' && strcmp(key, pkg) == 0) {
            qp_copy_token(mode_out, mode_cap, val, '\0');
            matched_pkg = true;
            break;
        }
    }

    if (!matched_pkg) {
        qp_copy_token(mode_out, mode_cap, default_mode, '\0');
    }
    return true;
}

static size_t qp_struct_size_for_version(uint32_t ver) {
    if (ver >= 7) {
        return 168;
    }
    if (ver == 6) {
        return 160;
    }
    if (ver == 5) {
        return 144;
    }
    if (ver == 4) {
        return 136;
    }
    if (ver == 3) {
        return 128;
    }
    if (ver == 2) {
        return 88;
    }
    return 56;
}

static bool qp_try_load_backend(const char *path,
                                const NativeBridgeCallbacks **out_itf,
                                void **out_handle) {
    void *handle = dlopen(path, QP_RTLD_NOW_GLOBAL);
    if (!handle) {
        const char *err = dlerror();
        __android_log_print(QP_LOG_ERROR, "QPBridge", "dlopen(%s) failed: %s",
                            path, err ? err : "unknown");
        return false;
    }
    const NativeBridgeCallbacks *itf =
        (const NativeBridgeCallbacks *)dlsym(handle, "NativeBridgeItf");
    if (!itf || !itf->initialize) {
        const char *err = dlerror();
        __android_log_print(QP_LOG_ERROR, "QPBridge", "dlsym(NativeBridgeItf in %s) failed: %s",
                            path, err ? err : "null");
        dlclose(handle);
        return false;
    }
    *out_handle = handle;
    *out_itf = itf;
    return true;
}

static bool qp_initialize(const void *runtime_cbs, const char *private_dir,
                          const char *instruction_set) {
    char pkg[256];
    pkg[0] = '\0';
    if (!qp_extract_pkg_from_dir(private_dir, pkg, sizeof(pkg))) {
        (void)qp_extract_pkg_from_cmdline(pkg, sizeof(pkg));
    }

    char mode[16];
    (void)qp_read_rules(pkg, mode, sizeof(mode));

    bool want_ndk = (strcmp(mode, "ndk") == 0);
    const char *primary_lib = want_ndk ? QP_LIB_NDK : QP_LIB_TETO;
    const char *fallback_lib = want_ndk ? QP_LIB_TETO : QP_LIB_NDK;
    const char *chosen_lib = primary_lib;
    const char *chosen_mode = want_ndk ? "ndk" : "teto";

    const NativeBridgeCallbacks *backend = NULL;
    void *handle = NULL;
    if (!qp_try_load_backend(primary_lib, &backend, &handle)) {
        chosen_lib = fallback_lib;
        chosen_mode = want_ndk ? "teto" : "ndk";
        if (!qp_try_load_backend(fallback_lib, &backend, &handle)) {
            g_error = "failed to load both Teto and NDK ARM64 backends";
            __android_log_print(QP_LOG_ERROR, "QPBridge",
                                "pkg=%s mode=%s FAILED to load both backends",
                                pkg[0] ? pkg : "unknown", mode);
            return false;
        }
    }

    // SO2 benefits from optimizing shorter hot regions on Teto. Keep explicit
    // environment overrides and other packages' JIT settings intact.
    if (strcmp(chosen_mode, "teto") == 0 && strcmp(pkg, "com.axlebolt.standoff2") == 0 &&
        setenv("BERBERIS_GEARUP_MIN_INSNS", "4", 0) != 0) {
        __android_log_print(QP_LOG_ERROR, "QPBridge", "failed to set SO2 JIT threshold");
    }

    g_backend_handle = handle;
    size_t copy_bytes = qp_struct_size_for_version(backend->version);
    if (copy_bytes > sizeof(NativeBridgeItf)) {
        copy_bytes = sizeof(NativeBridgeItf);
    }
    NativeBridgeCallbacks staged;
    memset(&staged, 0, sizeof(staged));
    memcpy(&staged, backend, copy_bytes);
    memcpy(&NativeBridgeItf, &staged, sizeof(NativeBridgeItf));

    __android_log_print(QP_LOG_INFO, "QPBridge",
                        "pkg=%s mode=%s lib=%s ver=%u",
                        pkg[0] ? pkg : "unknown", chosen_mode, chosen_lib,
                        backend->version);

    return backend->initialize(runtime_cbs, private_dir, instruction_set);
}

__attribute__((visibility("default")))
NativeBridgeCallbacks NativeBridgeItf = {
    .version = 6,
    .initialize = qp_initialize,
    .loadLibrary = NULL,
    .getTrampoline = NULL,
    .isSupported = qp_is_supported,
    .getAppEnv = qp_get_app_env,
    .isCompatibleWith = qp_is_compatible_with,
    .getSignalHandler = qp_get_signal_handler,
    .unloadLibrary = qp_unload_library,
    .getError = qp_get_error,
    .isPathSupported = qp_is_path_supported,
    .initAnonymousNamespace = qp_init_anon_ns,
    .createNamespace = qp_create_ns,
    .linkNamespaces = qp_link_ns,
    .loadLibraryExt = qp_load_library_ext,
    .getExportedNamespace = qp_get_exported_ns,
    .preZygoteFork = qp_pre_zygote_fork,
    .getTrampolineWithJNICallType = NULL,
    .getTrampolineForFunctionPointer = NULL,
    .isNativeBridgeFunctionPointer = qp_is_nb_func_ptr,
    .reserved_v7_v8 = NULL,
};
