#ifndef CUTILS_LOG_H_
#define CUTILS_LOG_H_

#include <android/log.h>

#ifndef LOG_TAG
#define LOG_TAG nullptr
#endif

#define android_printLog(prio, tag, ...) __android_log_print(prio, tag, __VA_ARGS__)

#ifndef LOG_PRI
#define LOG_PRI(priority, tag, ...) android_printLog(priority, tag, __VA_ARGS__)
#endif

#define ALOG(priority, tag, ...) LOG_PRI(ANDROID_##priority, tag, __VA_ARGS__)
#define ALOGV(...) ((void)0)
#define ALOGD(...) ALOG(LOG_DEBUG, LOG_TAG, __VA_ARGS__)
#define ALOGI(...) ALOG(LOG_INFO, LOG_TAG, __VA_ARGS__)
#define ALOGW(...) ALOG(LOG_WARN, LOG_TAG, __VA_ARGS__)
#define ALOGE(...) ALOG(LOG_ERROR, LOG_TAG, __VA_ARGS__)

#define LOG_ALWAYS_FATAL(...) (__android_log_assert(nullptr, LOG_TAG, __VA_ARGS__))

#define LOG_ALWAYS_FATAL_IF(cond, ...) \
  (__builtin_expect(!!(cond), 0) ? __android_log_assert(#cond, LOG_TAG, ##__VA_ARGS__) : (void)0)

#define ALOG_ASSERT(cond, ...) LOG_ALWAYS_FATAL_IF(!(cond), ##__VA_ARGS__)

#endif  // CUTILS_LOG_H_
