#include "ziparchive/zip_archive.h"

#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>
#include <zlib.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <string>
#include <unordered_map>
#include <vector>

struct ZipArchiveOpaque {
  int fd = -1;
  uint64_t file_size = 0;
  std::unordered_map<std::string, ZipEntry> entries;
};

namespace {

uint16_t ReadLe16(const uint8_t* p) {
  return static_cast<uint16_t>(p[0]) | (static_cast<uint16_t>(p[1]) << 8);
}

uint32_t ReadLe32(const uint8_t* p) {
  return static_cast<uint32_t>(p[0]) | (static_cast<uint32_t>(p[1]) << 8) |
         (static_cast<uint32_t>(p[2]) << 16) | (static_cast<uint32_t>(p[3]) << 24);
}

bool PreadAll(int fd, void* buf, size_t len, uint64_t off) {
  uint8_t* dst = static_cast<uint8_t*>(buf);
  size_t done = 0;
  while (done < len) {
    ssize_t n = ::pread(fd, dst + done, len - done, static_cast<off_t>(off + done));
    if (n < 0) {
      if (errno == EINTR) continue;
      return false;
    }
    if (n == 0) return false;
    done += static_cast<size_t>(n);
  }
  return true;
}

bool WriteAll(int fd, const void* buf, size_t len) {
  const uint8_t* src = static_cast<const uint8_t*>(buf);
  size_t done = 0;
  while (done < len) {
    ssize_t n = ::write(fd, src + done, len - done);
    if (n < 0) {
      if (errno == EINTR) continue;
      return false;
    }
    done += static_cast<size_t>(n);
  }
  return true;
}

}  // namespace

int32_t OpenArchive(const char* fileName, ZipArchiveHandle* handle) {
  *handle = nullptr;
  int fd = ::open(fileName, O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    return -1;
  }
  struct stat st;
  if (::fstat(fd, &st) != 0 || st.st_size < 22) {
    ::close(fd);
    return -1;
  }
  uint64_t file_size = static_cast<uint64_t>(st.st_size);
  size_t search_len = static_cast<size_t>(std::min<uint64_t>(file_size, 65557));
  uint64_t search_off = file_size - search_len;
  std::vector<uint8_t> tail(search_len);
  if (!PreadAll(fd, tail.data(), search_len, search_off)) {
    ::close(fd);
    return -1;
  }

  int64_t eocd_pos = -1;
  for (int64_t i = static_cast<int64_t>(search_len) - 22; i >= 0; --i) {
    if (ReadLe32(tail.data() + i) == 0x06054b50u) {
      uint16_t comment_len = ReadLe16(tail.data() + i + 20);
      if (static_cast<size_t>(i) + 22 + comment_len == search_len) {
        eocd_pos = i;
        break;
      }
    }
  }
  if (eocd_pos < 0) {
    ::close(fd);
    return -1;
  }

  const uint8_t* eocd = tail.data() + eocd_pos;
  uint32_t cd_size = ReadLe32(eocd + 12);
  uint32_t cd_off = ReadLe32(eocd + 16);
  if (static_cast<uint64_t>(cd_off) + cd_size > file_size) {
    ::close(fd);
    return -1;
  }

  std::vector<uint8_t> cd(cd_size);
  if (!PreadAll(fd, cd.data(), cd_size, cd_off)) {
    ::close(fd);
    return -1;
  }

  auto* archive = new ZipArchiveOpaque();
  archive->fd = fd;
  archive->file_size = file_size;

  size_t pos = 0;
  while (pos + 46 <= cd.size()) {
    if (ReadLe32(cd.data() + pos) != 0x02014b50u) {
      break;
    }
    uint16_t method = ReadLe16(cd.data() + pos + 10);
    uint32_t crc = ReadLe32(cd.data() + pos + 16);
    uint32_t comp_size = ReadLe32(cd.data() + pos + 20);
    uint32_t uncomp_size = ReadLe32(cd.data() + pos + 24);
    uint16_t name_len = ReadLe16(cd.data() + pos + 28);
    uint16_t extra_len = ReadLe16(cd.data() + pos + 30);
    uint16_t comment_len = ReadLe16(cd.data() + pos + 32);
    uint32_t lfh_off = ReadLe32(cd.data() + pos + 42);
    if (pos + 46 + name_len + extra_len + comment_len > cd.size()) {
      break;
    }
    std::string name(reinterpret_cast<const char*>(cd.data() + pos + 46), name_len);
    ZipEntry entry{};
    entry.method = method;
    entry.crc32 = crc;
    entry.compressed_length = comp_size;
    entry.uncompressed_length = uncomp_size;
    entry.offset = static_cast<int64_t>(lfh_off);
    archive->entries.emplace(std::move(name), entry);
    pos += 46 + name_len + extra_len + comment_len;
  }

  *handle = archive;
  return 0;
}

void CloseArchive(ZipArchiveHandle handle) {
  if (!handle) return;
  if (handle->fd >= 0) {
    ::close(handle->fd);
  }
  delete handle;
}

int32_t FindEntry(const ZipArchiveHandle handle, std::string_view entryName, ZipEntry* data) {
  if (!handle || !data) return -1;
  auto it = handle->entries.find(std::string(entryName));
  if (it == handle->entries.end()) {
    return -1;
  }
  *data = it->second;
  return 0;
}

int32_t ExtractEntryToFile(ZipArchiveHandle handle, ZipEntry* entry, int fd) {
  if (!handle || !entry || entry->offset < 0) return -1;
  uint8_t lfh[30];
  if (!PreadAll(handle->fd, lfh, sizeof(lfh), static_cast<uint64_t>(entry->offset))) {
    return -1;
  }
  if (ReadLe32(lfh) != 0x04034b50u) {
    return -1;
  }
  uint16_t name_len = ReadLe16(lfh + 26);
  uint16_t extra_len = ReadLe16(lfh + 28);
  uint64_t data_off = static_cast<uint64_t>(entry->offset) + 30 + name_len + extra_len;
  if (data_off + entry->compressed_length > handle->file_size) {
    return -1;
  }

  uint8_t in_buf[32768];
  if (entry->method == 0) {
    uint32_t rem = entry->uncompressed_length;
    uint64_t cur = data_off;
    uLong crc = crc32(0L, Z_NULL, 0);
    while (rem > 0) {
      size_t chunk = std::min<size_t>(rem, sizeof(in_buf));
      if (!PreadAll(handle->fd, in_buf, chunk, cur)) return -1;
      if (!WriteAll(fd, in_buf, chunk)) return -1;
      crc = crc32(crc, in_buf, static_cast<uInt>(chunk));
      cur += chunk;
      rem -= static_cast<uint32_t>(chunk);
    }
    return (static_cast<uint32_t>(crc) == entry->crc32) ? 0 : -1;
  }

  if (entry->method == 8) {
    z_stream zs{};
    if (inflateInit2(&zs, -MAX_WBITS) != Z_OK) {
      return -1;
    }
    uint8_t out_buf[32768];
    uint32_t rem = entry->compressed_length;
    uint64_t cur = data_off;
    uLong crc = crc32(0L, Z_NULL, 0);
    int zrc = Z_OK;
    while (rem > 0 && zrc != Z_STREAM_END) {
      size_t chunk = std::min<size_t>(rem, sizeof(in_buf));
      if (!PreadAll(handle->fd, in_buf, chunk, cur)) {
        inflateEnd(&zs);
        return -1;
      }
      cur += chunk;
      rem -= static_cast<uint32_t>(chunk);
      zs.next_in = in_buf;
      zs.avail_in = static_cast<uInt>(chunk);
      do {
        zs.next_out = out_buf;
        zs.avail_out = sizeof(out_buf);
        zrc = inflate(&zs, Z_NO_FLUSH);
        if (zrc != Z_OK && zrc != Z_STREAM_END) {
          inflateEnd(&zs);
          return -1;
        }
        size_t have = sizeof(out_buf) - zs.avail_out;
        if (have > 0) {
          if (!WriteAll(fd, out_buf, have)) {
            inflateEnd(&zs);
            return -1;
          }
          crc = crc32(crc, out_buf, static_cast<uInt>(have));
        }
      } while (zs.avail_out == 0 && zrc != Z_STREAM_END);
    }
    inflateEnd(&zs);
    if (zrc != Z_STREAM_END) return -1;
    return (static_cast<uint32_t>(crc) == entry->crc32) ? 0 : -1;
  }

  return -1;
}
