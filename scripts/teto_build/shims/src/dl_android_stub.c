#include <stddef.h>
#include <stdint.h>

void* android_create_namespace(const char* name,
                               const char* ld_library_path,
                               const char* default_library_path,
                               uint64_t type,
                               const char* permitted_when_isolated_path,
                               void* parent) {
  (void)name;
  (void)ld_library_path;
  (void)default_library_path;
  (void)type;
  (void)permitted_when_isolated_path;
  (void)parent;
  return 0;
}

void* android_get_exported_namespace(const char* name) {
  (void)name;
  return 0;
}

int android_init_anonymous_namespace(const char* shared_libs_sonames,
                                     const char* library_search_path) {
  (void)shared_libs_sonames;
  (void)library_search_path;
  return 0;
}

int android_link_namespaces(void* from, void* to, const char* shared_libs_sonames) {
  (void)from;
  (void)to;
  (void)shared_libs_sonames;
  return 0;
}
