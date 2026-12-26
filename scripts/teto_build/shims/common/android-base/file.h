#ifndef ANDROID_BASE_FILE_H_
#define ANDROID_BASE_FILE_H_

#include <string>
#include <string_view>

namespace android::base {

bool Realpath(const std::string& path, std::string* result);
std::string Basename(std::string_view path);
std::string Dirname(std::string_view path);
std::string GetExecutableDirectory();
bool ReadFileToString(const std::string& path, std::string* content, bool follow_symlinks = false);

}  // namespace android::base

#endif  // ANDROID_BASE_FILE_H_
