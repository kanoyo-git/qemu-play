#ifndef ANDROID_BASE_STRINGPRINTF_H_
#define ANDROID_BASE_STRINGPRINTF_H_

#include <cstdarg>
#include <string>

namespace android::base {

std::string StringPrintf(const char* fmt, ...) __attribute__((__format__(__printf__, 1, 2)));
void StringAppendF(std::string* dst, const char* fmt, ...)
    __attribute__((__format__(__printf__, 2, 3)));
void StringAppendV(std::string* dst, const char* fmt, va_list ap)
    __attribute__((__format__(__printf__, 2, 0)));

}  // namespace android::base

#endif  // ANDROID_BASE_STRINGPRINTF_H_
