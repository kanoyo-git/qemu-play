#ifndef ANDROID_BASE_STRINGS_H_
#define ANDROID_BASE_STRINGS_H_

#include <string>
#include <string_view>
#include <vector>

namespace android::base {

bool StartsWith(std::string_view s, std::string_view prefix);
bool StartsWith(std::string_view s, char prefix);
bool EndsWith(std::string_view s, std::string_view suffix);
bool EndsWith(std::string_view s, char suffix);
bool ConsumeSuffix(std::string_view* s, std::string_view suffix);
std::vector<std::string> Split(const std::string& s, const std::string& delimiters);

}  // namespace android::base

#endif  // ANDROID_BASE_STRINGS_H_
