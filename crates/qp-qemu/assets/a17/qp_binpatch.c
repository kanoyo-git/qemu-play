// BlissOS 20.2 only. Both files are private copies in tmpfs.
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int patch(const char *file, off_t size, off_t offset,
                 const unsigned char *guard, size_t len, size_t count) {
    unsigned char buf[32];
    const unsigned char nop[] = {0x90,0x90,0x90,0x90,0x90,0x90};
    struct stat st;
    int fd = open(file, O_RDWR | O_NOFOLLOW);
    if (fd < 0 || fstat(fd, &st) || st.st_size != size ||
        pread(fd, buf, len, offset - 8) != (ssize_t)len ||
        memcmp(buf, guard, len) ||
        pwrite(fd, nop, count, offset) != (ssize_t)count) {
        fprintf(stderr, "[qp-a17] refusing unexpected binary or failed write: %s\n", file);
        if (fd >= 0) close(fd);
        return 1;
    }
    return close(fd) != 0;
}

int main(void) {
    // Permit ADDFB2 without modifiers and touch events without a VT on GKI.
    static const unsigned char hwc[] = {
        0xff,0xff,0xff,0xff,0x00,0x48,0x39,0xd1,0x75,0x50,0x49,0x8b,0x4d,0x00,0x8b,0x39,0x41,0x8b
    };
    static const unsigned char input[] = {
        0x66,0x83,0xbd,0x98,0xe7,0xff,0xff,0x07,0x0f,0x85,0x78,0xfc,0xff,0xff,0x41,0x8b,0x54,0x24,0x04,0x41,0x3b,0x57
    };
    return patch("/dev/.qp_s/.qp_hwc/hwcomposer.drm_minigbm.so",237136,0x1ce70,hwc,sizeof hwc,2) ||
           patch("/dev/.qp_s/lib64/libinputflinger.so",5856744,0x32aafa,input,sizeof input,6);
}
