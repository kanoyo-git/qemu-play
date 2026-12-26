#include "android-base/file.h"
#include "android-base/stringprintf.h"
#include "android-base/strings.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#include <cstdio>
#include <cstring>

namespace android::base {

bool Realpath(const std::string& path, std::string* result) {
  result->clear();
  char* resolved = ::realpath(path.c_str(), nullptr);
  if (resolved == nullptr) {
    return false;
  }
  result->assign(resolved);
  ::free(resolved);
  return true;
}

std::string Basename(std::string_view path) {
  while (path.size() > 1 && path.back() == '/') {
    path.remove_suffix(1);
  }
  if (path.empty()) {
    return ".";
  }
  if (path == "/") {
    return "/";
  }
  size_t pos = path.rfind('/');
  if (pos == std::string_view::npos) {
    return std::string(path);
  }
  return std::string(path.substr(pos + 1));
}

std::string Dirname(std::string_view path) {
  while (path.size() > 1 && path.back() == '/') {
    path.remove_suffix(1);
  }
  if (path.empty()) {
    return ".";
  }
  size_t pos = path.rfind('/');
  if (pos == std::string_view::npos) {
    return ".";
  }
  if (pos == 0) {
    return "/";
  }
  while (pos > 1 && path[pos - 1] == '/') {
    --pos;
  }
  return std::string(path.substr(0, pos));
}

std::string GetExecutableDirectory() {
  char buf[PATH_MAX];
  ssize_t n = ::readlink("/proc/self/exe", buf, sizeof(buf) - 1);
  if (n <= 0) {
    return ".";
  }
  buf[n] = '\0';
  return Dirname(std::string_view(buf, static_cast<size_t>(n)));
}

bool ReadFileToString(const std::string& path, std::string* content, bool follow_symlinks) {
  content->clear();
  int flags = O_RDONLY | O_CLOEXEC | (follow_symlinks ? 0 : O_NOFOLLOW);
  int fd = ::open(path.c_str(), flags);
  if (fd < 0) {
    return false;
  }
  struct stat st;
  if (::fstat(fd, &st) == 0 && st.st_size > 0) {
    content->reserve(static_cast<size_t>(st.st_size));
  }
  char buf[8192];
  for (;;) {
    ssize_t n = ::read(fd, buf, sizeof(buf));
    if (n < 0) {
      if (errno == EINTR) continue;
      ::close(fd);
      return false;
    }
    if (n == 0) {
      break;
    }
    content->append(buf, static_cast<size_t>(n));
  }
  ::close(fd);
  return true;
}

bool StartsWith(std::string_view s, std::string_view prefix) {
  return s.size() >= prefix.size() && s.substr(0, prefix.size()) == prefix;
}

bool StartsWith(std::string_view s, char prefix) {
  return !s.empty() && s.front() == prefix;
}

bool EndsWith(std::string_view s, std::string_view suffix) {
  return s.size() >= suffix.size() && s.substr(s.size() - suffix.size()) == suffix;
}

bool EndsWith(std::string_view s, char suffix) {
  return !s.empty() && s.back() == suffix;
}

bool ConsumeSuffix(std::string_view* s, std::string_view suffix) {
  if (!EndsWith(*s, suffix)) {
    return false;
  }
  s->remove_suffix(suffix.size());
  return true;
}

std::vector<std::string> Split(const std::string& s, const std::string& delimiters) {
  std::vector<std::string> result;
  size_t base = 0;
  for (;;) {
    size_t found = s.find_first_of(delimiters, base);
    if (found == std::string::npos) {
      result.push_back(s.substr(base));
      break;
    }
    result.push_back(s.substr(base, found - base));
    base = found + 1;
  }
  return result;
}

void StringAppendV(std::string* dst, const char* fmt, va_list ap) {
  char stack_buf[1024];
  va_list ap_copy;
  va_copy(ap_copy, ap);
  int needed = std::vsnprintf(stack_buf, sizeof(stack_buf), fmt, ap_copy);
  va_end(ap_copy);
  if (needed <= 0) {
    return;
  }
  if (static_cast<size_t>(needed) < sizeof(stack_buf)) {
    dst->append(stack_buf, static_cast<size_t>(needed));
    return;
  }
  size_t old_size = dst->size();
  dst->resize(old_size + static_cast<size_t>(needed));
  std::vsnprintf(dst->data() + old_size, static_cast<size_t>(needed) + 1, fmt, ap);
}

void StringAppendF(std::string* dst, const char* fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
  StringAppendV(dst, fmt, ap);
  va_end(ap);
}

std::string StringPrintf(const char* fmt, ...) {
  std::string out;
  va_list ap;
  va_start(ap, fmt);
  StringAppendV(&out, fmt, ap);
  va_end(ap);
  return out;
}

}  // namespace android::base
