#include <android/log.h>

#include <cstdio>
#include <cstdlib>

extern "C" {

int __android_log_write(int prio, const char* tag, const char* text) {
  if (prio >= ANDROID_LOG_WARN) {
    return std::fprintf(stderr, "[%s] %s\n", tag ? tag : "berberis", text ? text : "");
  }
  return 0;
}

int __android_log_vprint(int prio, const char* tag, const char* fmt, va_list ap) {
  if (prio < ANDROID_LOG_WARN) {
    return 0;
  }
  std::fprintf(stderr, "[%s] ", tag ? tag : "berberis");
  int r = std::vfprintf(stderr, fmt, ap);
  std::fputc('\n', stderr);
  return r;
}

int __android_log_print(int prio, const char* tag, const char* fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
  int r = __android_log_vprint(prio, tag, fmt, ap);
  va_end(ap);
  return r;
}

void __android_log_assert(const char* cond, const char* tag, const char* fmt, ...) {
  std::fprintf(stderr, "[%s] FATAL ASSERT(%s): ", tag ? tag : "berberis", cond ? cond : "");
  if (fmt && fmt[0] != '\0') {
    va_list ap;
    va_start(ap, fmt);
    std::vfprintf(stderr, fmt, ap);
    va_end(ap);
  }
  std::fputc('\n', stderr);
  std::fflush(stderr);
  std::abort();
}

}  // extern "C"
