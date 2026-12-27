/* Standalone static APK metadata extractor and serial command receiver for guest Android
 * (zero Dalvik/ADB dependency).
 * Modes:
 *   qp_apk_label <apk> [lang]               — prints app display label
 *   qp_apk_label --icon <base.apk> [splits] — prints launcher icon (PNG/WebP) as base64 lines
 *   qp_apk_label --serial-rx [dev_path [tx_fifo]] — forwards QP_CMD:* lines from tty/virtio-serial
 *                                                   without echo, optionally multiplexing TX from tx_fifo
 *   qp_apk_label --meminfo-once <target_kb> <src> <dst>
 *   qp_apk_label --meminfo-loop <target_kb> <src> <dst> <interval_sec>
 */
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

#define QP_IME_BRIDGE_PORT 28941
#define QP_IME_CONNECTED_FLAG "/dev/.qp_ime_connected"
#define QP_INSTALL_STAGE_DIR "/data/local/tmp/qp_install"

#define RES_STRING_POOL_TYPE      0x0001u
#define RES_TABLE_TYPE            0x0002u
#define RES_XML_TYPE              0x0003u
#define RES_XML_START_ELEMENT     0x0102u
#define RES_XML_END_ELEMENT       0x0103u
#define RES_XML_RESOURCE_MAP      0x0180u
#define RES_TABLE_PACKAGE_TYPE    0x0200u
#define RES_TABLE_TYPE_TYPE       0x0201u

#define UTF8_FLAG      (1u << 8)
#define TYPE_REFERENCE 0x01u
#define TYPE_STRING    0x03u
#define ATTR_LABEL     0x01010001u
#define ATTR_ICON      0x01010002u
#define ATTR_NAME      0x01010003u
#define ATTR_DRAWABLE  0x01010199u
#define ATTR_ROUNDICON 0x0101052cu

#define FLAG_COMPLEX   0x0001u
#define FLAG_COMPACT   0x0008u
#define FLAG_SPARSE    0x01u
#define FLAG_OFFSET16  0x02u

#define MAX_MANIFEST_SIZE (16u * 1024u * 1024u)
#define MAX_ARSC_SIZE     (64u * 1024u * 1024u)
#define MAX_ICON_SIZE     (256u * 1024u)
#define MAX_ICON_XML_SIZE (128u * 1024u)
#define MAX_ICON_APKS     16
#define MAX_XML_CANDS     16

static uint16_t rd16(const uint8_t *p) {
    return (uint16_t)p[0] | ((uint16_t)p[1] << 8);
}

static uint32_t rd32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

/* ---- Minimal RFC 1951 raw DEFLATE decompressor ---- */

typedef struct {
    const uint8_t *src;
    size_t src_len;
    size_t pos;
    uint64_t bitbuf;
    int bitcnt;
} BitReader;

static void br_fill(BitReader *br) {
    while (br->bitcnt <= 56 && br->pos < br->src_len) {
        br->bitbuf |= ((uint64_t)br->src[br->pos++]) << br->bitcnt;
        br->bitcnt += 8;
    }
}

static int br_bits(BitReader *br, int n, uint32_t *out) {
    if (n == 0) { *out = 0; return 1; }
    br_fill(br);
    if (br->bitcnt < n) return 0;
    *out = (uint32_t)(br->bitbuf & ((1ULL << n) - 1ULL));
    br->bitbuf >>= n;
    br->bitcnt -= n;
    return 1;
}

static void br_align(BitReader *br) {
    int drop = br->bitcnt & 7;
    br->bitbuf >>= drop;
    br->bitcnt -= drop;
}

#define MAXBITS 15
typedef struct {
    int count[MAXBITS + 1];
    int symbol[320];
} Huff;

static int huff_build(Huff *h, const int *lengths, int num) {
    int i, offs[MAXBITS + 1];
    memset(h->count, 0, sizeof(h->count));
    for (i = 0; i < num; i++) {
        if (lengths[i] < 0 || lengths[i] > MAXBITS) return 0;
        h->count[lengths[i]]++;
    }
    if (h->count[0] == num) return 1;
    int left = 1;
    for (i = 1; i <= MAXBITS; i++) {
        left <<= 1;
        left -= h->count[i];
        if (left < 0) return 0;
    }
    offs[1] = 0;
    for (i = 1; i < MAXBITS; i++) offs[i + 1] = offs[i] + h->count[i];
    for (i = 0; i < num; i++) {
        if (lengths[i] != 0) h->symbol[offs[lengths[i]]++] = i;
    }
    return 1;
}

static int huff_decode(BitReader *br, const Huff *h, int *sym) {
    int len, code = 0, first = 0, index = 0;
    for (len = 1; len <= MAXBITS; len++) {
        uint32_t bit = 0;
        if (!br_bits(br, 1, &bit)) return 0;
        code |= (int)bit;
        int count = h->count[len];
        if (code - count < first) {
            *sym = h->symbol[index + (code - first)];
            return 1;
        }
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    return 0;
}

static int inflate_raw(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap, size_t *out_len) {
    static const int len_base[29] = {
        3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258
    };
    static const int len_ext[29] = {
        0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0
    };
    static const int dist_base[30] = {
        1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577
    };
    static const int dist_ext[30] = {
        0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13
    };
    static const int cl_order[19] = {
        16,17,18,0,8,7,9,6,10,5,11,4,12,3,13,2,14,1,15
    };

    BitReader br = { src, src_len, 0, 0, 0 };
    size_t dpos = 0;
    uint32_t bfinal = 0;

    do {
        uint32_t btype = 0;
        if (!br_bits(&br, 1, &bfinal) || !br_bits(&br, 2, &btype)) return 0;
        if (btype == 0) {
            br_align(&br);
            uint32_t len_lo = 0, len_hi = 0, nlen_lo = 0, nlen_hi = 0;
            if (!br_bits(&br, 8, &len_lo) || !br_bits(&br, 8, &len_hi) ||
                !br_bits(&br, 8, &nlen_lo) || !br_bits(&br, 8, &nlen_hi)) return 0;
            uint16_t len = (uint16_t)(len_lo | (len_hi << 8));
            uint16_t nlen = (uint16_t)(nlen_lo | (nlen_hi << 8));
            if ((uint16_t)~len != nlen || dpos + len > dst_cap) return 0;
            for (uint16_t i = 0; i < len; i++) {
                uint32_t byte = 0;
                if (!br_bits(&br, 8, &byte)) return 0;
                dst[dpos++] = (uint8_t)byte;
            }
        } else if (btype == 1 || btype == 2) {
            Huff lcode, dcode;
            if (btype == 1) {
                int ll[288], dl[32], i;
                for (i = 0; i <= 143; i++) ll[i] = 8;
                for (; i <= 255; i++) ll[i] = 9;
                for (; i <= 279; i++) ll[i] = 7;
                for (; i <= 287; i++) ll[i] = 8;
                for (i = 0; i < 32; i++) dl[i] = 5;
                if (!huff_build(&lcode, ll, 288) || !huff_build(&dcode, dl, 32)) return 0;
            } else {
                uint32_t hlit_r = 0, hdist_r = 0, hclen_r = 0;
                if (!br_bits(&br, 5, &hlit_r) || !br_bits(&br, 5, &hdist_r) ||
                    !br_bits(&br, 4, &hclen_r)) return 0;
                int nlen = (int)hlit_r + 257;
                int ndist = (int)hdist_r + 1;
                int ncode = (int)hclen_r + 4;
                if (nlen > 286 || ndist > 30) return 0;
                int lengths[320];
                memset(lengths, 0, sizeof(lengths));
                for (int i = 0; i < ncode; i++) {
                    uint32_t v = 0;
                    if (!br_bits(&br, 3, &v)) return 0;
                    lengths[cl_order[i]] = (int)v;
                }
                Huff clh;
                if (!huff_build(&clh, lengths, 19)) return 0;
                int idx = 0;
                while (idx < nlen + ndist) {
                    int sym = 0;
                    if (!huff_decode(&br, &clh, &sym)) return 0;
                    if (sym < 16) {
                        lengths[idx++] = sym;
                    } else {
                        int val = 0, rep = 0;
                        uint32_t ex = 0;
                        if (sym == 16) {
                            if (idx == 0 || !br_bits(&br, 2, &ex)) return 0;
                            val = lengths[idx - 1];
                            rep = 3 + (int)ex;
                        } else if (sym == 17) {
                            if (!br_bits(&br, 3, &ex)) return 0;
                            rep = 3 + (int)ex;
                        } else {
                            if (!br_bits(&br, 7, &ex)) return 0;
                            rep = 11 + (int)ex;
                        }
                        if (idx + rep > nlen + ndist) return 0;
                        while (rep-- > 0) lengths[idx++] = val;
                    }
                }
                if (!huff_build(&lcode, lengths, nlen) || !huff_build(&dcode, lengths + nlen, ndist)) {
                    return 0;
                }
            }
            for (;;) {
                int sym = 0;
                if (!huff_decode(&br, &lcode, &sym)) return 0;
                if (sym < 256) {
                    if (dpos >= dst_cap) return 0;
                    dst[dpos++] = (uint8_t)sym;
                } else if (sym == 256) {
                    break;
                } else {
                    int lidx = sym - 257;
                    if (lidx < 0 || lidx >= 29) return 0;
                    uint32_t ex = 0;
                    if (!br_bits(&br, len_ext[lidx], &ex)) return 0;
                    size_t length = (size_t)(len_base[lidx] + (int)ex);
                    int dsym = 0;
                    if (!huff_decode(&br, &dcode, &dsym) || dsym < 0 || dsym >= 30) return 0;
                    if (!br_bits(&br, dist_ext[dsym], &ex)) return 0;
                    size_t dist = (size_t)(dist_base[dsym] + (int)ex);
                    if (dist == 0 || dist > dpos || dpos + length > dst_cap) return 0;
                    for (size_t i = 0; i < length; i++) {
                        dst[dpos] = dst[dpos - dist];
                        dpos++;
                    }
                }
            }
        } else {
            return 0;
        }
    } while (!bfinal);

    *out_len = dpos;
    return 1;
}

/* ---- ZIP entry reader (Central Directory) ---- */

static uint8_t *zip_extract(FILE *f, long file_len, const char *target, size_t max_out, size_t *out_len) {
    long search_max = file_len < 65557L ? file_len : 65557L;
    if (search_max < 22) return NULL;
    uint8_t *tail = (uint8_t *)malloc((size_t)search_max);
    if (!tail) return NULL;
    if (fseek(f, file_len - search_max, SEEK_SET) != 0 ||
        fread(tail, 1, (size_t)search_max, f) != (size_t)search_max) {
        free(tail);
        return NULL;
    }
    long eocd_rel = -1;
    for (long i = search_max - 22; i >= 0; i--) {
        if (tail[i] == 0x50 && tail[i+1] == 0x4b && tail[i+2] == 0x05 && tail[i+3] == 0x06) {
            eocd_rel = i;
            break;
        }
    }
    if (eocd_rel < 0) { free(tail); return NULL; }
    uint16_t entries = rd16(tail + eocd_rel + 10);
    uint32_t cd_size = rd32(tail + eocd_rel + 12);
    uint32_t cd_off = rd32(tail + eocd_rel + 16);
    free(tail);
    if ((long)cd_off + (long)cd_size > file_len || cd_size > 16u * 1024u * 1024u) return NULL;

    uint8_t *cd = (uint8_t *)malloc(cd_size);
    if (!cd) return NULL;
    if (fseek(f, (long)cd_off, SEEK_SET) != 0 || fread(cd, 1, cd_size, f) != cd_size) {
        free(cd);
        return NULL;
    }

    size_t target_len = strlen(target);
    size_t pos = 0;
    uint16_t method = 0;
    uint32_t comp_size = 0, uncomp_size = 0, lfh_off = 0;
    int found = 0;
    for (uint16_t i = 0; i < entries && pos + 46 <= cd_size; i++) {
        if (rd32(cd + pos) != 0x02014b50u) break;
        uint16_t name_len = rd16(cd + pos + 28);
        uint16_t extra_len = rd16(cd + pos + 30);
        uint16_t comment_len = rd16(cd + pos + 32);
        if (pos + 46 + name_len > cd_size) break;
        if (name_len == target_len && memcmp(cd + pos + 46, target, target_len) == 0) {
            method = rd16(cd + pos + 10);
            comp_size = rd32(cd + pos + 20);
            uncomp_size = rd32(cd + pos + 24);
            lfh_off = rd32(cd + pos + 42);
            found = 1;
            break;
        }
        pos += 46 + name_len + extra_len + comment_len;
    }
    free(cd);
    if (!found || uncomp_size > max_out || comp_size > max_out) return NULL;
    if ((long)lfh_off + 30 > file_len) return NULL;

    uint8_t lfh[30];
    if (fseek(f, (long)lfh_off, SEEK_SET) != 0 || fread(lfh, 1, 30, f) != 30) return NULL;
    if (rd32(lfh) != 0x04034b50u) return NULL;
    uint32_t data_off = lfh_off + 30 + rd16(lfh + 26) + rd16(lfh + 28);
    if ((long)data_off + (long)comp_size > file_len) return NULL;

    uint8_t *comp = (uint8_t *)malloc(comp_size ? comp_size : 1);
    if (!comp) return NULL;
    if (comp_size > 0 && (fseek(f, (long)data_off, SEEK_SET) != 0 ||
        fread(comp, 1, comp_size, f) != comp_size)) {
        free(comp);
        return NULL;
    }

    if (method == 0) {
        *out_len = comp_size;
        return comp;
    } else if (method == 8) {
        uint8_t *out = (uint8_t *)malloc(uncomp_size ? uncomp_size : 1);
        if (!out) { free(comp); return NULL; }
        size_t actual = 0;
        int ok = inflate_raw(comp, comp_size, out, uncomp_size, &actual);
        free(comp);
        if (!ok) { free(out); return NULL; }
        *out_len = actual;
        return out;
    }
    free(comp);
    return NULL;
}

/* ---- Android StringPool / AXML / ARSC ---- */

typedef struct {
    const uint8_t *data;
    size_t size;
    uint32_t count;
    int utf8;
    size_t offsets_pos;
    size_t strings_pos;
} StringPool;

static int sp_parse(const uint8_t *chunk, size_t len, StringPool *sp) {
    if (len < 28 || rd16(chunk) != RES_STRING_POOL_TYPE) return 0;
    size_t hdr = rd16(chunk + 2);
    size_t csize = rd32(chunk + 4);
    if (hdr < 28 || csize > len || hdr > csize) return 0;
    uint32_t count = rd32(chunk + 8);
    uint32_t flags = rd32(chunk + 16);
    size_t strings_start = rd32(chunk + 20);
    if ((size_t)count > (csize - hdr) / 4 || strings_start > csize) return 0;
    sp->data = chunk;
    sp->size = csize;
    sp->count = count;
    sp->utf8 = (flags & UTF8_FLAG) != 0;
    sp->offsets_pos = hdr;
    sp->strings_pos = strings_start;
    return 1;
}

static size_t append_utf8_cp(uint32_t cp, char *out, size_t pos, size_t cap) {
    if (cp < 0x80) {
        if (pos + 1 < cap) out[pos++] = (char)cp;
    } else if (cp < 0x800) {
        if (pos + 2 < cap) {
            out[pos++] = (char)(0xc0 | (cp >> 6));
            out[pos++] = (char)(0x80 | (cp & 0x3f));
        }
    } else if (cp < 0x10000) {
        if (pos + 3 < cap) {
            out[pos++] = (char)(0xe0 | (cp >> 12));
            out[pos++] = (char)(0x80 | ((cp >> 6) & 0x3f));
            out[pos++] = (char)(0x80 | (cp & 0x3f));
        }
    } else if (cp <= 0x10ffff) {
        if (pos + 4 < cap) {
            out[pos++] = (char)(0xf0 | (cp >> 18));
            out[pos++] = (char)(0x80 | ((cp >> 12) & 0x3f));
            out[pos++] = (char)(0x80 | ((cp >> 6) & 0x3f));
            out[pos++] = (char)(0x80 | (cp & 0x3f));
        }
    }
    return pos;
}

static int sp_get(const StringPool *sp, uint32_t idx, char *out, size_t cap) {
    if (idx >= sp->count || cap == 0) return 0;
    uint32_t rel = rd32(sp->data + sp->offsets_pos + (size_t)idx * 4);
    size_t pos = sp->strings_pos + rel;
    if (pos >= sp->size) return 0;
    if (sp->utf8) {
        uint8_t b0 = sp->data[pos++];
        if (b0 & 0x80) { if (pos >= sp->size) return 0; pos++; }
        if (pos >= sp->size) return 0;
        size_t u8len = sp->data[pos++];
        if (u8len & 0x80) {
            if (pos >= sp->size) return 0;
            u8len = ((u8len & 0x7f) << 8) | sp->data[pos++];
        }
        if (pos + u8len > sp->size) return 0;
        size_t n = u8len < cap - 1 ? u8len : cap - 1;
        memcpy(out, sp->data + pos, n);
        out[n] = '\0';
        return 1;
    } else {
        if (pos + 2 > sp->size) return 0;
        size_t ulen = rd16(sp->data + pos); pos += 2;
        if (ulen & 0x8000) {
            if (pos + 2 > sp->size) return 0;
            ulen = ((ulen & 0x7fff) << 16) | rd16(sp->data + pos); pos += 2;
        }
        if (pos + ulen * 2 > sp->size) return 0;
        size_t opos = 0;
        for (size_t i = 0; i < ulen; i++) {
            uint32_t w = rd16(sp->data + pos + i * 2);
            if (w >= 0xd800 && w <= 0xdbff && i + 1 < ulen) {
                uint32_t w2 = rd16(sp->data + pos + (i + 1) * 2);
                if (w2 >= 0xdc00 && w2 <= 0xdfff) {
                    w = 0x10000 + (((w - 0xd800) << 10) | (w2 - 0xdc00));
                    i++;
                }
            }
            opos = append_utf8_cp(w, out, opos, cap);
        }
        out[opos] = '\0';
        return 1;
    }
}

static int lookup_type_entry(const uint8_t *tc, size_t len, size_t hdr, uint32_t entry,
                             uint8_t *vtype, uint32_t *vdata) {
    if (len < 20) return 0;
    uint8_t flags = tc[9];
    uint32_t count = rd32(tc + 12);
    size_t estart = rd32(tc + 16);
    if (estart > len) return 0;
    size_t rel = 0;
    int ok = 0;
    if (flags & FLAG_SPARSE) {
        for (uint32_t i = 0; i < count; i++) {
            size_t p = hdr + (size_t)i * 4;
            if (p + 4 > estart) break;
            if (rd16(tc + p) == entry) {
                rel = (size_t)rd16(tc + p + 2) * 4;
                ok = 1;
                break;
            }
        }
    } else if (flags & FLAG_OFFSET16) {
        if (entry < count && hdr + (size_t)entry * 2 + 2 <= estart) {
            uint16_t off = rd16(tc + hdr + (size_t)entry * 2);
            if (off != 0xffff) { rel = (size_t)off * 4; ok = 1; }
        }
    } else {
        if (entry < count && hdr + (size_t)entry * 4 + 4 <= estart) {
            uint32_t off = rd32(tc + hdr + (size_t)entry * 4);
            if (off != 0xffffffffu) { rel = (size_t)off; ok = 1; }
        }
    }
    if (!ok) return 0;
    size_t ep = estart + rel;
    if (ep + 8 > len) return 0;
    uint16_t esize = rd16(tc + ep);
    uint16_t eflags = rd16(tc + ep + 2);
    if (eflags & FLAG_COMPACT) {
        *vtype = (uint8_t)((eflags >> 8) & 0xff);
        *vdata = rd32(tc + ep + 4);
        return 1;
    }
    if (eflags & FLAG_COMPLEX) return 0;
    size_t vp = ep + esize;
    if (vp + 8 > len) return 0;
    *vtype = tc[vp + 3];
    *vdata = rd32(tc + vp + 4);
    return 1;
}

static int score_config(const uint8_t *tc, size_t len, const char *lang_pref) {
    if (len < 32) return 0;
    uint16_t mcc = rd16(tc + 24);
    uint16_t mnc = rd16(tc + 26);
    uint8_t l0 = tc[28], l1 = tc[29], c0 = tc[30], c1 = tc[31];
    int score;
    if (lang_pref && lang_pref[0] && lang_pref[1]) {
        uint8_t p0 = (uint8_t)lang_pref[0], p1 = (uint8_t)lang_pref[1];
        if (p0 >= 'A' && p0 <= 'Z') p0 += 32;
        if (p1 >= 'A' && p1 <= 'Z') p1 += 32;
        uint8_t a0 = (l0 >= 'A' && l0 <= 'Z') ? (l0 + 32) : l0;
        uint8_t a1 = (l1 >= 'A' && l1 <= 'Z') ? (l1 + 32) : l1;
        if (a0 == p0 && a1 == p1) score = 1000;
        else if (l0 == 0 && l1 == 0 && c0 == 0 && c1 == 0) score = 600;
        else if (l0 == 'e' && l1 == 'n') score = 400;
        else score = 100;
    } else {
        if (l0 == 0 && l1 == 0 && c0 == 0 && c1 == 0) score = 1000;
        else if (l0 == 'e' && l1 == 'n') score = 800;
        else score = 100;
    }
    if (c0 == 0 && c1 == 0) score += 20;
    if (mcc != 0 || mnc != 0) score -= 50;
    return score;
}

static int resolve_arsc(const uint8_t *arsc, size_t len, uint32_t res_id,
                        const char *lang_pref, int depth, char *out, size_t cap) {
    if (depth >= 4 || len < 12 || rd16(arsc) != RES_TABLE_TYPE) return 0;
    size_t hdr = rd16(arsc + 2);
    size_t total = rd32(arsc + 4);
    if (total > len) total = len;
    if (hdr < 12 || hdr > total) return 0;

    uint32_t t_pkg = (res_id >> 24) & 0xff;
    uint32_t t_type = (res_id >> 16) & 0xff;
    uint32_t t_entry = res_id & 0xffff;

    StringPool gpool;
    int has_pool = 0;
    int best_score = -1000000;
    int has_best = 0;
    uint8_t best_type = 0;
    uint32_t best_data = 0;

    size_t pos = hdr;
    while (pos + 8 <= total) {
        uint16_t ct = rd16(arsc + pos);
        size_t ch = rd16(arsc + pos + 2);
        size_t cs = rd32(arsc + pos + 4);
        if (cs < 8 || pos + cs > total || ch > cs) break;
        const uint8_t *c = arsc + pos;
        if (ct == RES_STRING_POOL_TYPE && !has_pool) {
            has_pool = sp_parse(c, cs, &gpool);
        } else if (ct == RES_TABLE_PACKAGE_TYPE && cs >= 12 && rd32(c + 8) == t_pkg) {
            size_t sub = ch;
            while (sub + 8 <= cs) {
                uint16_t st = rd16(c + sub);
                size_t sh = rd16(c + sub + 2);
                size_t ss = rd32(c + sub + 4);
                if (ss < 8 || sub + ss > cs || sh > ss) break;
                if (st == RES_TABLE_TYPE_TYPE && ss >= 20 && c[sub + 8] == t_type) {
                    uint8_t vt = 0;
                    uint32_t vd = 0;
                    if (lookup_type_entry(c + sub, ss, sh, t_entry, &vt, &vd) &&
                        (vt == TYPE_STRING || vt == TYPE_REFERENCE)) {
                        int sc = score_config(c + sub, ss, lang_pref);
                        if (!has_best || sc > best_score) {
                            has_best = 1;
                            best_score = sc;
                            best_type = vt;
                            best_data = vd;
                        }
                    }
                }
                sub += ss;
            }
        }
        pos += cs;
    }

    if (!has_best) return 0;
    if (best_type == TYPE_STRING) {
        return has_pool && sp_get(&gpool, best_data, out, cap);
    }
    if (best_type == TYPE_REFERENCE && best_data != 0 && best_data != res_id) {
        return resolve_arsc(arsc, len, best_data, lang_pref, depth + 1, out, cap);
    }
    return 0;
}

typedef struct {
    int present;
    uint8_t type;
    uint32_t data;
} LabelVal;

static LabelVal find_attr(const uint8_t *chunk, size_t csize, size_t abase, size_t asize,
                          uint16_t acount, uint32_t target_id, const char *target_name,
                          const StringPool *sp, const uint32_t *rmap, size_t rmap_len) {
    LabelVal none = { 0, 0, 0 };
    if (asize < 20) return none;
    char buf[64];
    for (uint16_t i = 0; i < acount; i++) {
        size_t off = abase + (size_t)i * asize;
        if (off + 20 > csize) break;
        uint32_t nidx = rd32(chunk + off + 4);
        int match = (nidx < rmap_len && rmap[nidx] == target_id);
        if (!match && sp_get(sp, nidx, buf, sizeof(buf)) && strcmp(buf, target_name) == 0) {
            match = 1;
        }
        if (!match) continue;
        uint8_t vt = chunk[off + 15];
        uint32_t vd = rd32(chunk + off + 16);
        if (vt == TYPE_STRING || (vt == TYPE_REFERENCE && vd != 0)) {
            LabelVal res = { 1, vt, vd };
            return res;
        }
        uint32_t raw = rd32(chunk + off + 8);
        if (raw != 0xffffffffu) {
            LabelVal res = { 1, TYPE_STRING, raw };
            return res;
        }
    }
    return none;
}

static void print_sanitized(const char *s) {
    int last_space = 1;
    int chars = 0;
    for (const unsigned char *p = (const unsigned char *)s; *p && chars < 64; p++) {
        if (*p < 0x20 || *p == 0x7f || *p == '|') continue;
        if (*p == ' ' || *p == '\t') {
            if (!last_space) {
                putchar(' ');
                last_space = 1;
                chars++;
            }
            continue;
        }
        putchar(*p);
        last_space = 0;
        if ((*p & 0xc0) != 0x80) chars++;
    }
    putchar('\n');
}

static int ends_with_ci(const char *s, const char *suffix) {
    size_t slen = strlen(s), suflen = strlen(suffix);
    if (slen < suflen) return 0;
    const char *p = s + (slen - suflen);
    for (size_t i = 0; i < suflen; i++) {
        unsigned char a = (unsigned char)p[i];
        unsigned char b = (unsigned char)suffix[i];
        if (a >= 'A' && a <= 'Z') a += 32;
        if (b >= 'A' && b <= 'Z') b += 32;
        if (a != b) return 0;
    }
    return 1;
}

static int is_valid_icon_bytes(const uint8_t *buf, size_t len) {
    static const uint8_t png_magic[8] = { 0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a };
    if (len >= 24 && memcmp(buf, png_magic, 8) == 0) return 1;
    if (len >= 12 && memcmp(buf, "RIFF", 4) == 0 && memcmp(buf + 8, "WEBP", 4) == 0) return 1;
    return 0;
}

static void print_base64_lines(const uint8_t *data, size_t len) {
    static const char tbl[65] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    char line[769];
    size_t lpos = 0;
    for (size_t i = 0; i < len; i += 3) {
        uint32_t v = ((uint32_t)data[i]) << 16;
        int rem = (int)(len - i);
        if (rem > 1) v |= ((uint32_t)data[i + 1]) << 8;
        if (rem > 2) v |= (uint32_t)data[i + 2];
        line[lpos++] = tbl[(v >> 18) & 0x3fu];
        line[lpos++] = tbl[(v >> 12) & 0x3fu];
        line[lpos++] = (rem > 1) ? tbl[(v >> 6) & 0x3fu] : '=';
        line[lpos++] = (rem > 2) ? tbl[v & 0x3fu] : '=';
        if (lpos >= 768) {
            line[lpos] = '\0';
            puts(line);
            lpos = 0;
        }
    }
    if (lpos > 0) {
        line[lpos] = '\0';
        puts(line);
    }
    fflush(stdout);
}

static int score_icon_density(uint16_t density) {
    switch (density) {
        case 320: return 1000; /* xhdpi */
        case 480: return 950;  /* xxhdpi */
        case 240: return 900;  /* hdpi */
        case 640: return 850;  /* xxxhdpi */
        case 160: return 700;  /* mdpi */
        case 0:   return 500;  /* default */
        case 120: return 300;  /* ldpi */
        case 65534: return 100; /* anydpi */
        case 65535: return 100; /* none */
        default: return 400;
    }
}

typedef struct {
    FILE *files[MAX_ICON_APKS];
    long lens[MAX_ICON_APKS];
    int count;
} ApkSet;

static uint8_t *apkset_extract(const ApkSet *set, const char *entry, size_t max_out, size_t *out_len) {
    for (int i = 0; i < set->count; i++) {
        uint8_t *buf = zip_extract(set->files[i], set->lens[i], entry, max_out, out_len);
        if (buf) return buf;
    }
    return NULL;
}

typedef struct {
    int found;
    int score;
    uint8_t *bytes;
    size_t len;
    char xml_cands[MAX_XML_CANDS][192];
    int xml_count;
} IconPick;

static void scan_arsc_for_icon(const uint8_t *arsc, size_t len, const ApkSet *apks,
                               uint32_t res_id, int is_round, int depth, IconPick *pick) {
    if (depth >= 4 || !arsc || len < 12 || rd16(arsc) != RES_TABLE_TYPE) return;
    size_t hdr = rd16(arsc + 2);
    size_t total = rd32(arsc + 4);
    if (total > len) total = len;
    if (hdr < 12 || hdr > total) return;

    uint32_t t_pkg = (res_id >> 24) & 0xff;
    uint32_t t_type = (res_id >> 16) & 0xff;
    uint32_t t_entry = res_id & 0xffff;

    StringPool gpool;
    int has_pool = 0;
    char path_buf[256];

    size_t pos = hdr;
    while (pos + 8 <= total) {
        uint16_t ct = rd16(arsc + pos);
        size_t ch = rd16(arsc + pos + 2);
        size_t cs = rd32(arsc + pos + 4);
        if (cs < 8 || pos + cs > total || ch > cs) break;
        const uint8_t *c = arsc + pos;
        if (ct == RES_STRING_POOL_TYPE && !has_pool) {
            has_pool = sp_parse(c, cs, &gpool);
        } else if (ct == RES_TABLE_PACKAGE_TYPE && cs >= 12 && rd32(c + 8) == t_pkg) {
            size_t sub = ch;
            while (sub + 8 <= cs) {
                uint16_t st = rd16(c + sub);
                size_t sh = rd16(c + sub + 2);
                size_t ss = rd32(c + sub + 4);
                if (ss < 8 || sub + ss > cs || sh > ss) break;
                if (st == RES_TABLE_TYPE_TYPE && ss >= 20 && c[sub + 8] == t_type) {
                    uint8_t vt = 0;
                    uint32_t vd = 0;
                    if (lookup_type_entry(c + sub, ss, sh, t_entry, &vt, &vd)) {
                        if (vt == TYPE_REFERENCE && vd != 0 && vd != res_id) {
                            scan_arsc_for_icon(arsc, len, apks, vd, is_round, depth + 1, pick);
                        } else if (vt == TYPE_STRING && has_pool &&
                                   sp_get(&gpool, vd, path_buf, sizeof(path_buf))) {
                            if (ends_with_ci(path_buf, ".9.png") || ends_with_ci(path_buf, ".9.webp")) {
                                /* skip nine-patch drawables */
                            } else if (ends_with_ci(path_buf, ".png") || ends_with_ci(path_buf, ".webp")) {
                                uint16_t density = 0;
                                if (ss >= 36 && rd32(c + sub + 20) >= 16) {
                                    density = rd16(c + sub + 34);
                                }
                                int sc = score_icon_density(density) + (is_round ? 0 : 10);
                                if (!pick->found || sc > pick->score) {
                                    size_t elen = 0;
                                    uint8_t *ebuf = apkset_extract(apks, path_buf, MAX_ICON_SIZE, &elen);
                                    if (ebuf && is_valid_icon_bytes(ebuf, elen)) {
                                        free(pick->bytes);
                                        pick->bytes = ebuf;
                                        pick->len = elen;
                                        pick->score = sc;
                                        pick->found = 1;
                                    } else {
                                        free(ebuf);
                                    }
                                }
                            } else if (ends_with_ci(path_buf, ".xml") && depth == 0 &&
                                       pick->xml_count < MAX_XML_CANDS && strlen(path_buf) < 191) {
                                int dup = 0;
                                for (int k = 0; k < pick->xml_count; k++) {
                                    if (strcmp(pick->xml_cands[k], path_buf) == 0) { dup = 1; break; }
                                }
                                if (!dup) {
                                    strcpy(pick->xml_cands[pick->xml_count++], path_buf);
                                }
                            }
                        }
                    }
                }
                sub += ss;
            }
        }
        pos += cs;
    }
}

static uint32_t find_adaptive_foreground_ref(const uint8_t *xml, size_t xml_len) {
    if (!xml || xml_len < 8 || rd16(xml) != RES_XML_TYPE) return 0;
    size_t hdr = rd16(xml + 2);
    size_t total = rd32(xml + 4);
    if (total > xml_len) total = xml_len;

    StringPool sp;
    int has_sp = 0;
    uint32_t *rmap = NULL;
    size_t rmap_len = 0;
    uint32_t fg_ref = 0;
    char name_buf[64];

    size_t pos = hdr;
    while (pos + 8 <= total && fg_ref == 0) {
        uint16_t ct = rd16(xml + pos);
        size_t ch = rd16(xml + pos + 2);
        size_t cs = rd32(xml + pos + 4);
        if (cs < 8 || pos + cs > total || ch > cs) break;
        const uint8_t *c = xml + pos;
        if (ct == RES_STRING_POOL_TYPE) {
            has_sp = sp_parse(c, cs, &sp);
        } else if (ct == RES_XML_RESOURCE_MAP) {
            free(rmap);
            rmap_len = (cs - ch) / 4;
            rmap = (uint32_t *)malloc((rmap_len ? rmap_len : 1) * sizeof(uint32_t));
            if (rmap) {
                for (size_t i = 0; i < rmap_len; i++) rmap[i] = rd32(c + ch + i * 4);
            } else {
                rmap_len = 0;
            }
        } else if (ct == RES_XML_START_ELEMENT && has_sp && cs >= 36) {
            uint32_t nidx = rd32(c + 20);
            size_t abase = 16 + rd16(c + 24);
            size_t asize = rd16(c + 26);
            uint16_t acount = rd16(c + 28);
            if (sp_get(&sp, nidx, name_buf, sizeof(name_buf)) && strcmp(name_buf, "foreground") == 0) {
                LabelVal v = find_attr(c, cs, abase, asize, acount, ATTR_DRAWABLE, "drawable",
                                       &sp, rmap, rmap_len);
                if (v.present && v.type == TYPE_REFERENCE && v.data != 0) {
                    fg_ref = v.data;
                }
            }
        }
        pos += cs;
    }
    free(rmap);
    return fg_ref;
}

static int run_icon_mode(int argc, char **argv) {
    if (argc < 3) return 1;
    ApkSet apks;
    memset(&apks, 0, sizeof(apks));
    for (int i = 2; i < argc && apks.count < MAX_ICON_APKS; i++) {
        FILE *f = fopen(argv[i], "rb");
        if (!f) continue;
        if (fseek(f, 0, SEEK_END) != 0) { fclose(f); continue; }
        long flen = ftell(f);
        if (flen <= 0) { fclose(f); continue; }
        apks.files[apks.count] = f;
        apks.lens[apks.count] = flen;
        apks.count++;
    }
    if (apks.count == 0) return 1;

    size_t xml_len = 0, arsc_len = 0;
    uint8_t *xml = zip_extract(apks.files[0], apks.lens[0], "AndroidManifest.xml",
                               MAX_MANIFEST_SIZE, &xml_len);
    uint8_t *arsc = zip_extract(apks.files[0], apks.lens[0], "resources.arsc",
                                MAX_ARSC_SIZE, &arsc_len);
    if (!xml || xml_len < 8 || rd16(xml) != RES_XML_TYPE || !arsc) {
        free(xml);
        free(arsc);
        for (int i = 0; i < apks.count; i++) fclose(apks.files[i]);
        return 1;
    }

    size_t hdr = rd16(xml + 2);
    size_t total = rd32(xml + 4);
    if (total > xml_len) total = xml_len;

    StringPool sp;
    int has_sp = 0;
    uint32_t *rmap = NULL;
    size_t rmap_len = 0;

    LabelVal app_icon = { 0, 0, 0 };
    LabelVal app_round = { 0, 0, 0 };
    LabelVal launch_icon = { 0, 0, 0 };
    LabelVal cur_act_icon = { 0, 0, 0 };
    int in_act = 0, in_flt = 0, has_main = 0, has_launch = 0;
    int depth = 0, act_depth = 0, flt_depth = 0;
    char name_buf[128], val_buf[256];

    size_t pos = hdr;
    while (pos + 8 <= total) {
        uint16_t ct = rd16(xml + pos);
        size_t ch = rd16(xml + pos + 2);
        size_t cs = rd32(xml + pos + 4);
        if (cs < 8 || pos + cs > total || ch > cs) break;
        const uint8_t *c = xml + pos;
        if (ct == RES_STRING_POOL_TYPE) {
            has_sp = sp_parse(c, cs, &sp);
        } else if (ct == RES_XML_RESOURCE_MAP) {
            free(rmap);
            rmap_len = (cs - ch) / 4;
            rmap = (uint32_t *)malloc((rmap_len ? rmap_len : 1) * sizeof(uint32_t));
            if (rmap) {
                for (size_t i = 0; i < rmap_len; i++) rmap[i] = rd32(c + ch + i * 4);
            } else {
                rmap_len = 0;
            }
        } else if (ct == RES_XML_START_ELEMENT) {
            depth++;
            if (has_sp && cs >= 36) {
                uint32_t nidx = rd32(c + 20);
                size_t abase = 16 + rd16(c + 24);
                size_t asize = rd16(c + 26);
                uint16_t acount = rd16(c + 28);
                if (sp_get(&sp, nidx, name_buf, sizeof(name_buf))) {
                    if (strcmp(name_buf, "application") == 0) {
                        LabelVal v = find_attr(c, cs, abase, asize, acount, ATTR_ICON, "icon",
                                               &sp, rmap, rmap_len);
                        if (v.present) app_icon = v;
                        LabelVal rv = find_attr(c, cs, abase, asize, acount, ATTR_ROUNDICON, "roundIcon",
                                                &sp, rmap, rmap_len);
                        if (rv.present) app_round = rv;
                    } else if (strcmp(name_buf, "activity") == 0 || strcmp(name_buf, "activity-alias") == 0) {
                        in_act = 1; act_depth = depth; has_main = 0; has_launch = 0;
                        cur_act_icon = find_attr(c, cs, abase, asize, acount, ATTR_ICON, "icon",
                                                 &sp, rmap, rmap_len);
                    } else if (in_act && strcmp(name_buf, "intent-filter") == 0) {
                        in_flt = 1; flt_depth = depth; has_main = 0; has_launch = 0;
                    } else if (in_flt && (strcmp(name_buf, "action") == 0 || strcmp(name_buf, "category") == 0)) {
                        LabelVal v = find_attr(c, cs, abase, asize, acount, ATTR_NAME, "name",
                                               &sp, rmap, rmap_len);
                        if (v.present && v.type == TYPE_STRING && sp_get(&sp, v.data, val_buf, sizeof(val_buf))) {
                            if (strcmp(name_buf, "action") == 0 && strcmp(val_buf, "android.intent.action.MAIN") == 0) {
                                has_main = 1;
                            } else if (strcmp(name_buf, "category") == 0 && strcmp(val_buf, "android.intent.category.LAUNCHER") == 0) {
                                has_launch = 1;
                            }
                        }
                    }
                }
            }
        } else if (ct == RES_XML_END_ELEMENT) {
            if (in_flt && depth == flt_depth) {
                if (has_main && has_launch && !launch_icon.present) launch_icon = cur_act_icon;
                in_flt = 0;
            }
            if (in_act && depth == act_depth) {
                in_act = 0;
                cur_act_icon.present = 0;
            }
            if (depth > 0) depth--;
        }
        pos += cs;
    }

    IconPick pick;
    memset(&pick, 0, sizeof(pick));

    if (app_icon.present && app_icon.type == TYPE_REFERENCE) {
        scan_arsc_for_icon(arsc, arsc_len, &apks, app_icon.data, 0, 0, &pick);
    }
    if (launch_icon.present && launch_icon.type == TYPE_REFERENCE) {
        scan_arsc_for_icon(arsc, arsc_len, &apks, launch_icon.data, 0, 0, &pick);
    }
    if (app_round.present && app_round.type == TYPE_REFERENCE) {
        scan_arsc_for_icon(arsc, arsc_len, &apks, app_round.data, 1, 0, &pick);
    }

    /* Fallback for adaptive-icon XML resources referencing a foreground raster drawable. */
    if (!pick.found) {
        for (int i = 0; i < pick.xml_count && !pick.found; i++) {
            size_t xlen = 0;
            uint8_t *xbuf = apkset_extract(&apks, pick.xml_cands[i], MAX_ICON_XML_SIZE, &xlen);
            if (!xbuf) continue;
            uint32_t fg_ref = find_adaptive_foreground_ref(xbuf, xlen);
            free(xbuf);
            if (fg_ref != 0) {
                scan_arsc_for_icon(arsc, arsc_len, &apks, fg_ref, 0, 1, &pick);
            }
        }
    }

    int rc = 1;
    if (pick.found && pick.bytes && pick.len > 0) {
        print_base64_lines(pick.bytes, pick.len);
        rc = 0;
    }
    free(pick.bytes);
    free(rmap);
    free(arsc);
    free(xml);
    for (int i = 0; i < apks.count; i++) fclose(apks.files[i]);
    return rc;
}

static int write_all_fd(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int write_all_nonblock(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                struct pollfd pfd;
                pfd.fd = fd;
                pfd.events = POLLOUT;
                pfd.revents = 0;
                if (poll(&pfd, 1, 50) <= 0) return -1;
                continue;
            }
            return -1;
        }
        if (n == 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int open_ime_listener(void) {
    int s = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (s < 0) return -1;
    int one = 1;
    (void)setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(QP_IME_BRIDGE_PORT);
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0 || listen(s, 4) != 0) {
        close(s);
        return -1;
    }
    return s;
}

static void feed_serial_rx_bytes(
    const char *raw,
    ssize_t n,
    char *line,
    size_t line_cap,
    size_t *lpos,
    int *overflow,
    int *ime_fd
) {
    for (ssize_t i = 0; i < n; i++) {
        char ch = raw[i];
        if (ch == '\r' || ch == '\n') {
            if (!*overflow && *lpos > 12 && strncmp(line, "QP_CMD:TEXT:", 12) == 0 &&
                ime_fd && *ime_fd >= 0) {
                /* Forward directly to QemuPlayIME as "TEXT:<b64>\n" without waking the shell loop. */
                line[*lpos] = '\n';
                if (write_all_nonblock(*ime_fd, line + 7, (*lpos - 7) + 1) == 0) {
                    *lpos = 0;
                    *overflow = 0;
                    continue;
                }
                close(*ime_fd);
                *ime_fd = -1;
            }
            if (!*overflow && *lpos > 7 && strncmp(line, "QP_CMD:", 7) == 0) {
                line[*lpos] = '\0';
                puts(line);
                fflush(stdout);
            }
            *lpos = 0;
            *overflow = 0;
        } else if (!*overflow) {
            if (*lpos + 2 < line_cap) {
                line[(*lpos)++] = ch;
            } else {
                *overflow = 1;
            }
        }
    }
}

static int emit_ime_state(int ctrl_fd, int state, int *last_state) {
    if (state == *last_state) return 0;
    *last_state = state;
    if (ctrl_fd < 0) return 0;
    const char *msg = state ? "QP_IME=1\n" : "QP_IME=0\n";
    return write_all_fd(ctrl_fd, msg, 9);
}

static int feed_ime_rx_bytes(
    const char *raw,
    ssize_t n,
    char *line,
    size_t line_cap,
    size_t *lpos,
    int ctrl_fd,
    int *last_ime_state
) {
    for (ssize_t i = 0; i < n; i++) {
        char ch = raw[i];
        if (ch == '\r' || ch == '\n') {
            if (*lpos == 5 && memcmp(line, "IME=1", 5) == 0) {
                if (emit_ime_state(ctrl_fd, 1, last_ime_state) != 0) return -1;
            } else if (*lpos == 5 && memcmp(line, "IME=0", 5) == 0) {
                if (emit_ime_state(ctrl_fd, 0, last_ime_state) != 0) return -1;
            }
            *lpos = 0;
        } else if (*lpos + 1 < line_cap) {
            line[(*lpos)++] = ch;
        } else {
            *lpos = 0;
        }
    }
    return 0;
}

static int run_serial_rx_mode(const char *dev_path, const char *tx_fifo_path) {
    (void)signal(SIGPIPE, SIG_IGN);
    int fd = open(dev_path, (tx_fifo_path ? O_RDWR : O_RDONLY) | O_NOCTTY);
    if (fd < 0) return 1;

    struct termios tio;
    if (tcgetattr(fd, &tio) == 0) {
        /* Disable local echo and signal generation so host commands never leak into serial.log. */
        tio.c_lflag &= ~(tcflag_t)(ECHO | ECHOE | ECHOK | ECHONL | ISIG | ICANON);
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        tcsetattr(fd, TCSANOW, &tio);
    }

    int listen_fd = open_ime_listener();
    int ime_fd = -1;
    int last_ime_state = -1;
    int ctrl_tx_fd = tx_fifo_path ? fd : -1;
    unlink(QP_IME_CONNECTED_FLAG);

    char raw[1024];
    char line[4096];
    size_t lpos = 0;
    int overflow = 0;
    char ime_raw[256];
    char ime_line[64];
    size_t ime_lpos = 0;

    int fifo_fd = -1;
    if (tx_fifo_path) {
        char tmp_path[512];
        int tlen = snprintf(tmp_path, sizeof(tmp_path), "%s.tmp", tx_fifo_path);
        if (tlen < 0 || (size_t)tlen >= sizeof(tmp_path)) {
            if (listen_fd >= 0) close(listen_fd);
            close(fd);
            return 1;
        }
        unlink(tmp_path);
        if (mkfifo(tmp_path, 0600) != 0) {
            if (listen_fd >= 0) close(listen_fd);
            close(fd);
            return 1;
        }
        /* Keep O_RDWR so shell writers never block on open() and EOF never spins poll(). */
        fifo_fd = open(tmp_path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
        if (fifo_fd < 0 || rename(tmp_path, tx_fifo_path) != 0) {
            if (fifo_fd >= 0) close(fifo_fd);
            unlink(tmp_path);
            if (listen_fd >= 0) close(listen_fd);
            close(fd);
            return 1;
        }
    }

    char txbuf[4096];
    int done = 0;
    while (!done) {
        struct pollfd fds[4];
        fds[0].fd = fd;
        fds[0].events = POLLIN;
        fds[0].revents = 0;
        fds[1].fd = fifo_fd;
        fds[1].events = (fifo_fd >= 0) ? POLLIN : 0;
        fds[1].revents = 0;
        fds[2].fd = listen_fd;
        fds[2].events = (listen_fd >= 0) ? POLLIN : 0;
        fds[2].revents = 0;
        fds[3].fd = ime_fd;
        fds[3].events = (ime_fd >= 0) ? POLLIN : 0;
        fds[3].revents = 0;

        int rc = poll(fds, 4, -1);
        if (rc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (fifo_fd >= 0 && (fds[1].revents & POLLIN)) {
            for (;;) {
                ssize_t m = read(fifo_fd, txbuf, sizeof(txbuf));
                if (m > 0) {
                    if (write_all_fd(fd, txbuf, (size_t)m) != 0) {
                        done = 1;
                        break;
                    }
                } else if (m < 0 && errno == EINTR) {
                    continue;
                } else if (m < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                    break;
                } else {
                    break;
                }
            }
            if (done) break;
        }
        if (listen_fd >= 0 && (fds[2].revents & POLLIN)) {
            for (;;) {
                int cfd = accept(listen_fd, NULL, NULL);
                if (cfd < 0) {
                    if (errno == EINTR) continue;
                    break;
                }
                int fl = fcntl(cfd, F_GETFL, 0);
                if (fl >= 0) (void)fcntl(cfd, F_SETFL, fl | O_NONBLOCK);
                int fdfl = fcntl(cfd, F_GETFD, 0);
                if (fdfl >= 0) (void)fcntl(cfd, F_SETFD, fdfl | FD_CLOEXEC);
                int one = 1;
                (void)setsockopt(cfd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
                if (ime_fd >= 0) close(ime_fd);
                ime_fd = cfd;
                ime_lpos = 0;
                {
                    int mfd = open(QP_IME_CONNECTED_FLAG, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
                    if (mfd >= 0) close(mfd);
                }
            }
        }
        if (ime_fd >= 0 && (fds[3].revents & (POLLIN | POLLHUP | POLLERR))) {
            int drop_ime = 0;
            if (fds[3].revents & POLLIN) {
                for (;;) {
                    ssize_t k = read(ime_fd, ime_raw, sizeof(ime_raw));
                    if (k > 0) {
                        if (feed_ime_rx_bytes(ime_raw, k, ime_line, sizeof(ime_line), &ime_lpos,
                                              ctrl_tx_fd, &last_ime_state) != 0) {
                            done = 1;
                            break;
                        }
                    } else if (k == 0) {
                        drop_ime = 1;
                        break;
                    } else if (errno == EINTR) {
                        continue;
                    } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                        break;
                    } else {
                        drop_ime = 1;
                        break;
                    }
                }
            }
            if (done) break;
            if (drop_ime || (fds[3].revents & (POLLHUP | POLLERR))) {
                close(ime_fd);
                ime_fd = -1;
                ime_lpos = 0;
                unlink(QP_IME_CONNECTED_FLAG);
                if (last_ime_state == 1) {
                    if (emit_ime_state(ctrl_tx_fd, 0, &last_ime_state) != 0) break;
                }
            }
        }
        if (fds[0].revents & POLLIN) {
            ssize_t n = read(fd, raw, sizeof(raw));
            if (n < 0) {
                if (errno != EINTR && errno != EAGAIN) break;
            } else if (n == 0) {
                break;
            } else {
                feed_serial_rx_bytes(raw, n, line, sizeof(line), &lpos, &overflow, &ime_fd);
                if (ferror(stdout)) break;
            }
        }
        if ((fds[0].revents & (POLLERR | POLLNVAL)) ||
            ((fds[0].revents & POLLHUP) && !(fds[0].revents & POLLIN))) {
            break;
        }
    }

    if (ime_fd >= 0) close(ime_fd);
    unlink(QP_IME_CONNECTED_FLAG);
    if (listen_fd >= 0) close(listen_fd);
    if (fifo_fd >= 0) close(fifo_fd);
    close(fd);
    return 0;
}

static int is_safe_basename(const char *s) {
    if (!s || !s[0]) return 0;
    size_t len = strlen(s);
    if (len > 160 || strcmp(s, ".") == 0 || strcmp(s, "..") == 0) return 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)s[i];
        if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
              (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-')) {
            return 0;
        }
    }
    return 1;
}

static int is_safe_pkg_name(const char *s) {
    if (!is_safe_basename(s)) return 0;
    return strchr(s, '.') != NULL;
}

static void clear_install_stage_dir(void) {
    DIR *d = opendir(QP_INSTALL_STAGE_DIR);
    if (d) {
        struct dirent *de;
        char p[512];
        while ((de = readdir(d)) != NULL) {
            if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0) continue;
            int n = snprintf(p, sizeof(p), "%s/%s", QP_INSTALL_STAGE_DIR, de->d_name);
            if (n > 0 && (size_t)n < sizeof(p)) (void)unlink(p);
        }
        closedir(d);
    }
    (void)mkdir(QP_INSTALL_STAGE_DIR, 0755);
    (void)chmod(QP_INSTALL_STAGE_DIR, 0755);
}

static int xfer_write_all(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                struct pollfd pfd = { fd, POLLOUT, 0 };
                int rc = poll(&pfd, 1, 5000);
                if (rc <= 0 || (pfd.revents & (POLLERR | POLLHUP | POLLNVAL))) return -1;
                continue;
            }
            return -1;
        }
        if (n == 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int read_exact_fd(int fd, uint8_t *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t n = read(fd, buf + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                struct pollfd pfd = { fd, POLLIN, 0 };
                int rc = poll(&pfd, 1, 15000);
                if (rc <= 0) return -1;
                if ((pfd.revents & (POLLERR | POLLNVAL)) ||
                    ((pfd.revents & POLLHUP) && !(pfd.revents & POLLIN))) {
                    return -1;
                }
                continue;
            }
            return -1;
        }
        if (n == 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

/* Returns line length >= 0, -1 on host disconnect mid-line/stream, -2 on fatal device error. */
static int read_line_fd(int fd, char *out, size_t cap, int wait_connect) {
    size_t pos = 0;
    for (;;) {
        struct pollfd pfd = { fd, POLLIN, 0 };
        int rc = poll(&pfd, 1, wait_connect ? -1 : 15000);
        if (rc < 0) {
            if (errno == EINTR) continue;
            return -2;
        }
        if (rc == 0) {
            return -1;
        }
        if (pfd.revents & (POLLERR | POLLNVAL)) {
            return -2;
        }
        if (!(pfd.revents & POLLIN)) {
            if (pfd.revents & POLLHUP) {
                if (wait_connect) {
                    /* Keep the virtio-serial port open while host is disconnected so QEMU never
                     * marks guest_connected=false and drops the first bytes of the next transfer. */
                    pos = 0;
                    (void)poll(NULL, 0, 50);
                    continue;
                }
                return -1;
            }
            continue;
        }
        char ch = 0;
        ssize_t n = read(fd, &ch, 1);
        if (n < 0) {
            if (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK) continue;
            return -2;
        }
        if (n == 0) {
            if (wait_connect) {
                pos = 0;
                (void)poll(NULL, 0, 50);
                continue;
            }
            return -1;
        }
        if (ch == '\n') {
            out[pos] = '\0';
            return (int)pos;
        }
        if (ch == '\r') continue;
        if (pos + 1 < cap) {
            out[pos++] = ch;
        }
    }
}

static int run_sh_capture(const char *script, char *err_out, size_t err_cap) {
    int pfd[2];
    if (pipe(pfd) != 0) return -1;
    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return -1;
    }
    if (pid == 0) {
        close(pfd[0]);
        dup2(pfd[1], STDOUT_FILENO);
        dup2(pfd[1], STDERR_FILENO);
        close(pfd[1]);
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            close(devnull);
        }
        execl("/system/bin/sh", "sh", "-c", script, (char *)NULL);
        _exit(127);
    }
    close(pfd[1]);
    size_t pos = 0;
    char tmp[256];
    for (;;) {
        ssize_t n = read(pfd[0], tmp, sizeof(tmp));
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        for (ssize_t i = 0; i < n && pos + 1 < err_cap; i++) {
            char c = tmp[i];
            if (c == '\r' || c == '\n') c = ' ';
            if ((unsigned char)c >= 0x20 && (unsigned char)c < 0x7f) {
                err_out[pos++] = c;
            }
        }
    }
    err_out[pos] = '\0';
    close(pfd[0]);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return -1;
    }
    return (WIFEXITED(status) && WEXITSTATUS(status) == 0) ? 0 : -1;
}

static int run_xfer_rx_mode(const char *dev_path) {
    (void)signal(SIGPIPE, SIG_IGN);
    int fd = open(dev_path, O_RDWR | O_NOCTTY | O_NONBLOCK);
    if (fd < 0) return 1;

    struct termios tio;
    if (tcgetattr(fd, &tio) == 0) {
        tio.c_iflag &= ~(tcflag_t)(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
        tio.c_oflag &= ~(tcflag_t)OPOST;
        tio.c_lflag &= ~(tcflag_t)(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
        tio.c_cflag &= ~(tcflag_t)(CSIZE | PARENB);
        tio.c_cflag |= CS8;
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        tcsetattr(fd, TCSANOW, &tio);
    }

    uint8_t *iobuf = (uint8_t *)malloc(65536);
    if (!iobuf) {
        close(fd);
        return 1;
    }

    char line[512];
    for (;;) {
        int lrc = read_line_fd(fd, line, sizeof(line), 1);
        if (lrc == -2) break;
        if (lrc < 0 || line[0] == '\0') continue;

        if (strcmp(line, "PING") == 0) {
            (void)xfer_write_all(fd, "PONG\n", 5);
        } else if (strcmp(line, "CLEAR") == 0) {
            clear_install_stage_dir();
            (void)xfer_write_all(fd, "OK\n", 3);
        } else if (strncmp(line, "PUT ", 4) == 0) {
            char *sp = strchr(line + 4, ' ');
            if (!sp) {
                (void)xfer_write_all(fd, "ERR bad_put\n", 12);
                continue;
            }
            *sp = '\0';
            uint64_t total = strtoull(line + 4, NULL, 10);
            const char *fname = sp + 1;
            if (!is_safe_basename(fname)) {
                /* Drain payload to keep stream aligned even on rejected filename. */
                uint64_t rem = total;
                int aborted = 0;
                while (rem > 0) {
                    size_t chunk = rem > 65536 ? 65536 : (size_t)rem;
                    if (read_exact_fd(fd, iobuf, chunk) != 0) { aborted = 1; break; }
                    rem -= chunk;
                }
                if (aborted) {
                    clear_install_stage_dir();
                    continue;
                }
                (void)xfer_write_all(fd, "ERR bad_name\n", 13);
                continue;
            }
            (void)mkdir(QP_INSTALL_STAGE_DIR, 0755);
            (void)chmod(QP_INSTALL_STAGE_DIR, 0755);
            char dst[512];
            int dlen = snprintf(dst, sizeof(dst), "%s/%s", QP_INSTALL_STAGE_DIR, fname);
            int wfd = (dlen > 0 && (size_t)dlen < sizeof(dst))
                ? open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644)
                : -1;
            int write_ok = (wfd >= 0);
            int aborted = 0;
            uint64_t rem = total;
            while (rem > 0) {
                size_t chunk = rem > 65536 ? 65536 : (size_t)rem;
                if (read_exact_fd(fd, iobuf, chunk) != 0) {
                    aborted = 1;
                    break;
                }
                if (write_ok && write_all_fd(wfd, (const char *)iobuf, chunk) != 0) {
                    write_ok = 0;
                }
                rem -= chunk;
            }
            if (wfd >= 0) {
                if (write_ok && !aborted) (void)fsync(wfd);
                close(wfd);
            }
            if (aborted) {
                clear_install_stage_dir();
                continue;
            }
            if (write_ok) {
                (void)xfer_write_all(fd, "OK\n", 3);
            } else {
                (void)xfer_write_all(fd, "ERR write_failed\n", 17);
            }
        } else if (strncmp(line, "INSTALL ", 8) == 0) {
            unsigned int n_apks = 0, n_obbs = 0;
            if (sscanf(line + 8, "%u %u", &n_apks, &n_obbs) != 2 || n_apks == 0 || n_apks > 64 || n_obbs > 16) {
                (void)xfer_write_all(fd, "ERR bad_install_args\n", 21);
                continue;
            }
            char apks[64][176];
            char obb_src[16][176];
            char obb_pkg[16][176];
            char obb_dst[16][176];
            int valid = 1;
            int aborted = 0;
            for (unsigned int i = 0; i < n_apks; i++) {
                if (read_line_fd(fd, line, sizeof(line), 0) < 0) { aborted = 1; break; }
                if (!is_safe_basename(line) || strlen(line) >= sizeof(apks[0])) valid = 0;
                else strcpy(apks[i], line);
            }
            for (unsigned int i = 0; !aborted && i < n_obbs; i++) {
                if (read_line_fd(fd, line, sizeof(line), 0) < 0) { aborted = 1; break; }
                char *p1 = strchr(line, '|');
                char *p2 = p1 ? strchr(p1 + 1, '|') : NULL;
                if (!p1 || !p2) { valid = 0; continue; }
                *p1 = '\0';
                *p2 = '\0';
                const char *s = line;
                const char *pkg = p1 + 1;
                const char *dst = p2 + 1;
                if (!is_safe_basename(s) || !is_safe_pkg_name(pkg) || !is_safe_basename(dst) ||
                    strlen(s) >= sizeof(obb_src[0]) || strlen(pkg) >= sizeof(obb_pkg[0]) || strlen(dst) >= sizeof(obb_dst[0])) {
                    valid = 0;
                } else {
                    strcpy(obb_src[i], s);
                    strcpy(obb_pkg[i], pkg);
                    strcpy(obb_dst[i], dst);
                }
            }
            if (aborted) {
                clear_install_stage_dir();
                continue;
            }
            if (!valid) {
                clear_install_stage_dir();
                (void)xfer_write_all(fd, "ERR invalid_manifest\n", 21);
                continue;
            }
            /* Build POSIX sh command using strictly validated basenames. */
            char *script = (char *)malloc(32768);
            if (!script) {
                clear_install_stage_dir();
                (void)xfer_write_all(fd, "ERR oom\n", 8);
                continue;
            }
            size_t spos = 0;
            spos += (size_t)snprintf(
                script + spos, 32768 - spos,
                "settings put global verifier_verify_adb_installs 0 >/dev/null 2>&1 || true\n"
                "settings put global package_verifier_enable 0 >/dev/null 2>&1 || true\n"
                "settings put global package_verifier_user_consent -1 >/dev/null 2>&1 || true\n"
            );
            if (n_apks == 1) {
                spos += (size_t)snprintf(
                    script + spos, 32768 - spos,
                    "set -e; pm install -r -g '%s/%s'\n",
                    QP_INSTALL_STAGE_DIR, apks[0]
                );
            } else {
                spos += (size_t)snprintf(
                    script + spos, 32768 - spos,
                    "set -e\n"
                    "OUT=$(pm install-create -r -g 2>&1)\n"
                    "SID=$(printf '%%s' \"$OUT\" | sed -n 's/.*\\[\\([0-9][0-9]*\\)\\].*/\\1/p' | head -n 1)\n"
                    "[ -n \"$SID\" ] || { echo \"$OUT\"; exit 1; }\n"
                );
                for (unsigned int i = 0; i < n_apks && spos + 512 < 32768; i++) {
                    spos += (size_t)snprintf(
                        script + spos, 32768 - spos,
                        "F='%s/%s'; SZ=$(wc -c < \"$F\" | tr -d ' '); pm install-write -S \"$SZ\" \"$SID\" 's%u.apk' \"$F\" || { pm install-abandon \"$SID\" >/dev/null 2>&1 || true; exit 1; }\n",
                        QP_INSTALL_STAGE_DIR, apks[i], i
                    );
                }
                spos += (size_t)snprintf(
                    script + spos, 32768 - spos,
                    "pm install-commit \"$SID\" || { pm install-abandon \"$SID\" >/dev/null 2>&1 || true; exit 1; }\n"
                );
            }
            for (unsigned int i = 0; i < n_obbs && spos + 512 < 32768; i++) {
                spos += (size_t)snprintf(
                    script + spos, 32768 - spos,
                    "mkdir -p '/sdcard/Android/obb/%s' && mv -f '%s/%s' '/sdcard/Android/obb/%s/%s' && chmod 0644 '/sdcard/Android/obb/%s/%s'\n",
                    obb_pkg[i], QP_INSTALL_STAGE_DIR, obb_src[i], obb_pkg[i], obb_dst[i], obb_pkg[i], obb_dst[i]
                );
            }
            char err_buf[384];
            err_buf[0] = '\0';
            int ok = run_sh_capture(script, err_buf, sizeof(err_buf));
            free(script);
            clear_install_stage_dir();
            if (ok == 0) {
                (void)xfer_write_all(fd, "OK\n", 3);
            } else {
                char resp[448];
                int rlen = snprintf(resp, sizeof(resp), "ERR %s\n", err_buf[0] ? err_buf : "pm_install_failed");
                if (rlen > 0) (void)xfer_write_all(fd, resp, (size_t)rlen);
            }
        } else {
            (void)xfer_write_all(fd, "ERR unknown_cmd\n", 16);
        }
    }

    free(iobuf);
    close(fd);
    return 0;
}

static char g_mem_in[16384];
static char g_mem_out[16384];

static int write_meminfo_once(uint64_t target_kb, const char *src_path, const char *dst_path) {
    int rfd = open(src_path, O_RDONLY);
    if (rfd < 0) return 1;
    size_t in_len = 0;
    while (in_len + 1 < sizeof(g_mem_in)) {
        ssize_t r = read(rfd, g_mem_in + in_len, (sizeof(g_mem_in) - 1) - in_len);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) break;
        in_len += (size_t)r;
    }
    close(rfd);
    if (in_len == 0) return 1;
    g_mem_in[in_len] = '\0';

    uint64_t real_total = 0;
    uint64_t real_avail = 0;
    const char *p = g_mem_in;
    while (*p) {
        const char *eol = p;
        while (*eol && *eol != '\n') ++eol;
        if (strncmp(p, "MemTotal:", 9) == 0) {
            real_total = strtoull(p + 9, NULL, 10);
        } else if (strncmp(p, "MemAvailable:", 13) == 0) {
            real_avail = strtoull(p + 13, NULL, 10);
        }
        p = (*eol == '\n') ? (eol + 1) : eol;
    }
    if (real_total == 0) return 1;

    /* Keep MemAvailable truthful below 1 GiB so lmkd reclaims background apps before kernel OOM. */
    uint64_t avail = real_avail;
    if (target_kb > real_total && real_avail > 1048576ULL) {
        uint64_t delta = target_kb - real_total;
        uint64_t over = real_avail - 1048576ULL;
        uint64_t ramp = (over >= 1048576ULL) ? 1048576ULL : over;
        uint64_t scaled = (delta * ramp) / 1048576ULL;
        avail = real_avail + scaled;
        uint64_t used = (real_total > real_avail) ? (real_total - real_avail) : 0;
        uint64_t cap = (target_kb > used) ? (target_kb - used) : real_avail;
        if (avail > cap) avail = cap;
    }

    size_t out_len = 0;
    p = g_mem_in;
    while (*p) {
        const char *eol = p;
        while (*eol && *eol != '\n') ++eol;
        size_t line_len = (size_t)(eol - p);
        size_t rem = (sizeof(g_mem_out) - 1) - out_len;
        if (strncmp(p, "MemTotal:", 9) == 0) {
            int n = snprintf(g_mem_out + out_len, rem, "%-16s%8llu kB\n",
                             "MemTotal:", (unsigned long long)target_kb);
            if (n > 0 && (size_t)n < rem) out_len += (size_t)n;
        } else if (strncmp(p, "MemAvailable:", 13) == 0) {
            int n = snprintf(g_mem_out + out_len, rem, "%-16s%8llu kB\n",
                             "MemAvailable:", (unsigned long long)avail);
            if (n > 0 && (size_t)n < rem) out_len += (size_t)n;
        } else {
            size_t need = line_len + ((*eol == '\n') ? 1u : 0u);
            if (need <= rem) {
                memcpy(g_mem_out + out_len, p, line_len);
                out_len += line_len;
                if (*eol == '\n') g_mem_out[out_len++] = '\n';
            }
        }
        p = (*eol == '\n') ? (eol + 1) : eol;
    }
    if (out_len == 0) return 1;

    /* Keep line widths stable and overwrite in-place via pwrite before ftruncate. */
    int wfd = open(dst_path, O_WRONLY | O_CREAT, 0644);
    if (wfd < 0) return 1;
    size_t off = 0;
    while (off < out_len) {
        ssize_t w = pwrite(wfd, g_mem_out + off, out_len - off, (off_t)off);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) {
            close(wfd);
            return 1;
        }
        off += (size_t)w;
    }
    (void)ftruncate(wfd, (off_t)out_len);
    close(wfd);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) return 1;
    if (strcmp(argv[1], "--icon") == 0) {
        return run_icon_mode(argc, argv);
    }
    if (strcmp(argv[1], "--serial-rx") == 0) {
        const char *dev = (argc >= 3 && argv[2][0]) ? argv[2] : "/dev/ttyS0";
        const char *tx_fifo = (argc >= 4 && argv[3][0]) ? argv[3] : NULL;
        return run_serial_rx_mode(dev, tx_fifo);
    }
    if (strcmp(argv[1], "--xfer-rx") == 0 && argc >= 3 && argv[2][0]) {
        return run_xfer_rx_mode(argv[2]);
    }
    if (strcmp(argv[1], "--meminfo-once") == 0 && argc >= 5) {
        uint64_t target_kb = strtoull(argv[2], NULL, 10);
        if (target_kb == 0) return 1;
        return write_meminfo_once(target_kb, argv[3], argv[4]);
    }
    if (strcmp(argv[1], "--meminfo-loop") == 0 && argc >= 6) {
        uint64_t target_kb = strtoull(argv[2], NULL, 10);
        unsigned int interval = (unsigned int)strtoul(argv[5], NULL, 10);
        if (target_kb == 0 || interval == 0) return 1;
        for (;;) {
            (void)write_meminfo_once(target_kb, argv[3], argv[4]);
            sleep(interval);
        }
    }
    const char *apk_path = argv[1];
    const char *lang_pref = (argc >= 3 && argv[2][0]) ? argv[2] : NULL;

    FILE *f = fopen(apk_path, "rb");
    if (!f) return 1;
    if (fseek(f, 0, SEEK_END) != 0) { fclose(f); return 1; }
    long file_len = ftell(f);
    if (file_len <= 0) { fclose(f); return 1; }

    size_t xml_len = 0, arsc_len = 0;
    uint8_t *xml = zip_extract(f, file_len, "AndroidManifest.xml", MAX_MANIFEST_SIZE, &xml_len);
    if (!xml || xml_len < 8 || rd16(xml) != RES_XML_TYPE) {
        free(xml);
        fclose(f);
        return 1;
    }
    uint8_t *arsc = zip_extract(f, file_len, "resources.arsc", MAX_ARSC_SIZE, &arsc_len);
    fclose(f);

    size_t hdr = rd16(xml + 2);
    size_t total = rd32(xml + 4);
    if (total > xml_len) total = xml_len;

    StringPool sp;
    int has_sp = 0;
    uint32_t *rmap = NULL;
    size_t rmap_len = 0;

    LabelVal app_lbl = { 0, 0, 0 };
    LabelVal launch_lbl = { 0, 0, 0 };
    LabelVal cur_act_lbl = { 0, 0, 0 };
    int in_act = 0, in_flt = 0, has_main = 0, has_launch = 0;
    int depth = 0, act_depth = 0, flt_depth = 0;
    char name_buf[128], val_buf[256];

    size_t pos = hdr;
    while (pos + 8 <= total) {
        uint16_t ct = rd16(xml + pos);
        size_t ch = rd16(xml + pos + 2);
        size_t cs = rd32(xml + pos + 4);
        if (cs < 8 || pos + cs > total || ch > cs) break;
        const uint8_t *c = xml + pos;
        if (ct == RES_STRING_POOL_TYPE) {
            has_sp = sp_parse(c, cs, &sp);
        } else if (ct == RES_XML_RESOURCE_MAP) {
            free(rmap);
            rmap_len = (cs - ch) / 4;
            rmap = (uint32_t *)malloc((rmap_len ? rmap_len : 1) * sizeof(uint32_t));
            if (rmap) {
                for (size_t i = 0; i < rmap_len; i++) rmap[i] = rd32(c + ch + i * 4);
            } else {
                rmap_len = 0;
            }
        } else if (ct == RES_XML_START_ELEMENT) {
            depth++;
            if (has_sp && cs >= 36) {
                uint32_t nidx = rd32(c + 20);
                size_t abase = 16 + rd16(c + 24);
                size_t asize = rd16(c + 26);
                uint16_t acount = rd16(c + 28);
                if (sp_get(&sp, nidx, name_buf, sizeof(name_buf))) {
                    if (strcmp(name_buf, "application") == 0) {
                        LabelVal v = find_attr(c, cs, abase, asize, acount, ATTR_LABEL, "label", &sp, rmap, rmap_len);
                        if (v.present) app_lbl = v;
                    } else if (strcmp(name_buf, "activity") == 0 || strcmp(name_buf, "activity-alias") == 0) {
                        in_act = 1; act_depth = depth; has_main = 0; has_launch = 0;
                        cur_act_lbl = find_attr(c, cs, abase, asize, acount, ATTR_LABEL, "label", &sp, rmap, rmap_len);
                    } else if (in_act && strcmp(name_buf, "intent-filter") == 0) {
                        in_flt = 1; flt_depth = depth; has_main = 0; has_launch = 0;
                    } else if (in_flt && (strcmp(name_buf, "action") == 0 || strcmp(name_buf, "category") == 0)) {
                        LabelVal v = find_attr(c, cs, abase, asize, acount, ATTR_NAME, "name", &sp, rmap, rmap_len);
                        if (v.present && v.type == TYPE_STRING && sp_get(&sp, v.data, val_buf, sizeof(val_buf))) {
                            if (strcmp(name_buf, "action") == 0 && strcmp(val_buf, "android.intent.action.MAIN") == 0) {
                                has_main = 1;
                            } else if (strcmp(name_buf, "category") == 0 && strcmp(val_buf, "android.intent.category.LAUNCHER") == 0) {
                                has_launch = 1;
                            }
                        }
                    }
                }
            }
        } else if (ct == RES_XML_END_ELEMENT) {
            if (in_flt && depth == flt_depth) {
                if (has_main && has_launch && !launch_lbl.present) launch_lbl = cur_act_lbl;
                in_flt = 0;
            }
            if (in_act && depth == act_depth) {
                in_act = 0;
                cur_act_lbl.present = 0;
            }
            if (depth > 0) depth--;
        }
        pos += cs;
    }

    int ok = 0;
    LabelVal cands[2] = { app_lbl, launch_lbl };
    for (int i = 0; i < 2 && !ok; i++) {
        if (!cands[i].present) continue;
        if (cands[i].type == TYPE_STRING && has_sp) {
            ok = sp_get(&sp, cands[i].data, val_buf, sizeof(val_buf));
        } else if (cands[i].type == TYPE_REFERENCE && arsc) {
            ok = resolve_arsc(arsc, arsc_len, cands[i].data, lang_pref, 0, val_buf, sizeof(val_buf));
        }
        if (ok && val_buf[0] == '\0') ok = 0;
    }

    free(rmap);
    free(arsc);
    free(xml);
    if (!ok) return 1;
    print_sanitized(val_buf);
    return 0;
}
