#ifndef PROCINFO_PROCESS_MAP_H_
#define PROCINFO_PROCESS_MAP_H_

#include <sys/mman.h>
#include <sys/types.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>

namespace android::procinfo {

template <typename Callback>
bool ReadMapFile(const std::string& map_file, const Callback& callback) {
  FILE* fp = std::fopen(map_file.c_str(), "re");
  if (!fp) {
    return false;
  }
  char line[4096];
  while (std::fgets(line, sizeof(line), fp)) {
    uint64_t start = 0;
    uint64_t end = 0;
    uint64_t pgoff = 0;
    unsigned long dev_major = 0;
    unsigned long dev_minor = 0;
    unsigned long long inode = 0;
    char perms[8] = {};
    int name_pos = 0;
    int matched = std::sscanf(line, "%lx-%lx %7s %lx %lx:%lx %llu %n", &start, &end, perms,
                              &pgoff, &dev_major, &dev_minor, &inode, &name_pos);
    if (matched < 7) {
      continue;
    }
    uint16_t flags = 0;
    if (perms[0] == 'r') flags |= PROT_READ;
    if (perms[1] == 'w') flags |= PROT_WRITE;
    if (perms[2] == 'x') flags |= PROT_EXEC;
    bool shared = (perms[3] == 's');
    const char* name = "";
    if (name_pos > 0 && line[name_pos] != '\0') {
      size_t len = std::strlen(line + name_pos);
      while (len > 0 && (line[name_pos + len - 1] == '\n' || line[name_pos + len - 1] == '\r')) {
        line[name_pos + --len] = '\0';
      }
      name = line + name_pos;
    }
    callback(start, end, flags, pgoff, static_cast<ino_t>(inode), name, shared);
  }
  std::fclose(fp);
  return true;
}

}  // namespace android::procinfo

#endif  // PROCINFO_PROCESS_MAP_H_
