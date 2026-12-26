#ifndef ZIPARCHIVE_ZIP_ARCHIVE_H_
#define ZIPARCHIVE_ZIP_ARCHIVE_H_

#include <cstdint>
#include <string_view>

struct ZipArchiveOpaque;
using ZipArchiveHandle = ZipArchiveOpaque*;

struct ZipEntry {
  uint16_t method = 0;
  uint32_t compressed_length = 0;
  uint32_t uncompressed_length = 0;
  uint32_t crc32 = 0;
  int64_t offset = 0;
};

int32_t OpenArchive(const char* fileName, ZipArchiveHandle* handle);
void CloseArchive(ZipArchiveHandle handle);
int32_t FindEntry(const ZipArchiveHandle handle, std::string_view entryName, ZipEntry* data);
int32_t ExtractEntryToFile(ZipArchiveHandle handle, ZipEntry* entry, int fd);

#endif  // ZIPARCHIVE_ZIP_ARCHIVE_H_
