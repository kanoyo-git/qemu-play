/* Standalone static adaptive wallpaper generator for guest Android.
 * Usage: qp_wallpaper_gen <emblem.png> <out.png> <width> <height>
 * Zero external library dependencies (compiles with gcc -O2 -static -s).
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MIN_DIM 320
#define MAX_DIM 4096
#define MAX_EMBLEM_FILE (8u * 1024u * 1024u)
#define MAX_EMBLEM_DIM 2048u

static uint32_t rd32be(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static void wr32be(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v >> 24);
    p[1] = (uint8_t)(v >> 16);
    p[2] = (uint8_t)(v >> 8);
    p[3] = (uint8_t)v;
}

static float my_abs(float x) {
    return x < 0.0f ? -x : x;
}

static float my_clamp(float x, float lo, float hi) {
    if (x < lo) return lo;
    if (x > hi) return hi;
    return x;
}

static float my_sqrt(float x) {
    if (x <= 0.0f) return 0.0f;
    float r = x > 1.0f ? x * 0.5f : 1.0f;
    for (int i = 0; i < 12; i++) {
        r = 0.5f * (r + x / r);
    }
    return r;
}

/* ---- CRC-32 and Adler-32 ---- */

static uint32_t crc_table[256];
static int crc_ready = 0;

static void crc_init(void) {
    if (crc_ready) return;
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) {
            c = (c & 1u) ? (0xEDB88320u ^ (c >> 1)) : (c >> 1);
        }
        crc_table[i] = c;
    }
    crc_ready = 1;
}

static uint32_t crc32_update(uint32_t crc, const uint8_t *buf, size_t len) {
    crc_init();
    uint32_t c = crc ^ 0xFFFFFFFFu;
    for (size_t i = 0; i < len; i++) {
        c = crc_table[(c ^ buf[i]) & 0xFFu] ^ (c >> 8);
    }
    return c ^ 0xFFFFFFFFu;
}

static uint32_t adler32_compute(const uint8_t *buf, size_t len) {
    uint32_t s1 = 1u, s2 = 0u;
    const uint32_t mod = 65521u;
    size_t i = 0;
    while (i < len) {
        size_t chunk = len - i;
        if (chunk > 5552u) chunk = 5552u;
        for (size_t j = 0; j < chunk; j++) {
            s1 += buf[i + j];
            s2 += s1;
        }
        s1 %= mod;
        s2 %= mod;
        i += chunk;
    }
    return (s2 << 16) | s1;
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

/* ---- PNG RGBA/RGB decoder ---- */

static uint8_t paeth(uint8_t a, uint8_t b, uint8_t c) {
    int p = (int)a + (int)b - (int)c;
    int pa = p - (int)a; if (pa < 0) pa = -pa;
    int pb = p - (int)b; if (pb < 0) pb = -pb;
    int pc = p - (int)c; if (pc < 0) pc = -pc;
    if (pa <= pb && pa <= pc) return a;
    if (pb <= pc) return b;
    return c;
}

static int load_emblem_png(const char *path, uint32_t *out_w, uint32_t *out_h, uint8_t **out_rgba) {
    static const uint8_t sig[8] = { 0x89, 'P', 'N', 'G', 0x0D, 0x0A, 0x1A, 0x0A };
    FILE *f = fopen(path, "rb");
    if (!f) return 0;
    if (fseek(f, 0, SEEK_END) != 0) { fclose(f); return 0; }
    long flen_l = ftell(f);
    if (flen_l < 33 || (uint64_t)flen_l > MAX_EMBLEM_FILE) { fclose(f); return 0; }
    size_t flen = (size_t)flen_l;
    if (fseek(f, 0, SEEK_SET) != 0) { fclose(f); return 0; }

    uint8_t *file = (uint8_t *)malloc(flen);
    if (!file) { fclose(f); return 0; }
    if (fread(file, 1, flen, f) != flen) { free(file); fclose(f); return 0; }
    fclose(f);

    if (memcmp(file, sig, 8) != 0) { free(file); return 0; }

    uint32_t w = 0, h = 0;
    uint8_t bpp = 0;
    int have_ihdr = 0;
    uint8_t *idat = (uint8_t *)malloc(flen);
    if (!idat) { free(file); return 0; }
    size_t idat_len = 0;

    size_t pos = 8;
    while (pos + 12 <= flen) {
        uint32_t clen = rd32be(file + pos);
        const uint8_t *ctype = file + pos + 4;
        if (pos + 12 + (size_t)clen > flen || pos + 12 + (size_t)clen < pos) {
            free(idat); free(file); return 0;
        }
        const uint8_t *cdata = file + pos + 8;
        if (memcmp(ctype, "IHDR", 4) == 0) {
            if (clen != 13) { free(idat); free(file); return 0; }
            w = rd32be(cdata);
            h = rd32be(cdata + 4);
            uint8_t depth = cdata[8];
            uint8_t coltype = cdata[9];
            uint8_t comp = cdata[10];
            uint8_t filt = cdata[11];
            uint8_t inter = cdata[12];
            if (w == 0 || h == 0 || w > MAX_EMBLEM_DIM || h > MAX_EMBLEM_DIM ||
                depth != 8 || comp != 0 || filt != 0 || inter != 0 ||
                (coltype != 6 && coltype != 2)) {
                free(idat); free(file); return 0;
            }
            bpp = (coltype == 6) ? 4 : 3;
            have_ihdr = 1;
        } else if (memcmp(ctype, "IDAT", 4) == 0) {
            memcpy(idat + idat_len, cdata, clen);
            idat_len += clen;
        } else if (memcmp(ctype, "IEND", 4) == 0) {
            break;
        }
        pos += 12 + (size_t)clen;
    }
    free(file);

    if (!have_ihdr || idat_len < 6) { free(idat); return 0; }
    uint8_t cmf = idat[0], flg = idat[1];
    if ((cmf & 0x0Fu) != 8u || ((((uint32_t)cmf << 8) | flg) % 31u) != 0u || (flg & 0x20u) != 0u) {
        free(idat);
        return 0;
    }

    size_t stride = (size_t)w * bpp;
    size_t raw_cap = (size_t)h * (stride + 1);
    uint8_t *raw = (uint8_t *)malloc(raw_cap);
    if (!raw) { free(idat); return 0; }
    size_t raw_len = 0;
    int ok = inflate_raw(idat + 2, idat_len - 2, raw, raw_cap, &raw_len);
    free(idat);
    if (!ok || raw_len != raw_cap) { free(raw); return 0; }

    uint8_t *rgba = (uint8_t *)malloc((size_t)w * h * 4);
    uint8_t *prev = (uint8_t *)calloc(stride, 1);
    uint8_t *curr = (uint8_t *)malloc(stride);
    if (!rgba || !prev || !curr) {
        free(rgba); free(prev); free(curr); free(raw);
        return 0;
    }

    for (uint32_t y = 0; y < h; y++) {
        const uint8_t *srow = raw + (size_t)y * (stride + 1);
        uint8_t ft = srow[0];
        const uint8_t *src = srow + 1;
        for (size_t x = 0; x < stride; x++) {
            uint8_t a = (x >= bpp) ? curr[x - bpp] : 0;
            uint8_t b = prev[x];
            uint8_t c = (x >= bpp) ? prev[x - bpp] : 0;
            switch (ft) {
                case 0: curr[x] = src[x]; break;
                case 1: curr[x] = (uint8_t)(src[x] + a); break;
                case 2: curr[x] = (uint8_t)(src[x] + b); break;
                case 3: curr[x] = (uint8_t)(src[x] + (((int)a + (int)b) >> 1)); break;
                case 4: curr[x] = (uint8_t)(src[x] + paeth(a, b, c)); break;
                default:
                    free(rgba); free(prev); free(curr); free(raw);
                    return 0;
            }
        }
        uint8_t *drow = rgba + (size_t)y * w * 4;
        if (bpp == 4) {
            memcpy(drow, curr, (size_t)w * 4);
        } else {
            for (uint32_t x = 0; x < w; x++) {
                drow[x * 4 + 0] = curr[x * 3 + 0];
                drow[x * 4 + 1] = curr[x * 3 + 1];
                drow[x * 4 + 2] = curr[x * 3 + 2];
                drow[x * 4 + 3] = 255;
            }
        }
        memcpy(prev, curr, stride);
    }

    free(prev);
    free(curr);
    free(raw);
    *out_w = w;
    *out_h = h;
    *out_rgba = rgba;
    return 1;
}

/* ---- Minimal RFC 1951 fixed-Huffman LZ77 zlib compressor ---- */

typedef struct {
    uint8_t *buf;
    size_t len;
    size_t cap;
    uint64_t bitbuf;
    int bitcnt;
} BitWriter;

static int bw_reserve(BitWriter *bw, size_t extra) {
    if (bw->len + extra <= bw->cap) return 1;
    size_t ncap = bw->cap ? bw->cap * 2 : 65536;
    while (ncap < bw->len + extra) ncap *= 2;
    uint8_t *nb = (uint8_t *)realloc(bw->buf, ncap);
    if (!nb) return 0;
    bw->buf = nb;
    bw->cap = ncap;
    return 1;
}

static int bw_put_lsb(BitWriter *bw, uint32_t bits, int count) {
    bw->bitbuf |= ((uint64_t)bits) << bw->bitcnt;
    bw->bitcnt += count;
    while (bw->bitcnt >= 8) {
        if (!bw_reserve(bw, 1)) return 0;
        bw->buf[bw->len++] = (uint8_t)(bw->bitbuf & 0xFFu);
        bw->bitbuf >>= 8;
        bw->bitcnt -= 8;
    }
    return 1;
}

static int bw_put_msb(BitWriter *bw, uint32_t code, int count) {
    uint32_t rev = 0;
    for (int i = 0; i < count; i++) {
        rev = (rev << 1) | ((code >> i) & 1u);
    }
    return bw_put_lsb(bw, rev, count);
}

static int bw_fixed_lit(BitWriter *bw, int sym) {
    if (sym <= 143) return bw_put_msb(bw, (uint32_t)(0x30 + sym), 8);
    if (sym <= 255) return bw_put_msb(bw, (uint32_t)(0x190 + (sym - 144)), 9);
    if (sym <= 279) return bw_put_msb(bw, (uint32_t)(sym - 256), 7);
    return bw_put_msb(bw, (uint32_t)(0xC0 + (sym - 280)), 8);
}

static int bw_fixed_match(BitWriter *bw, int length, int dist) {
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

    int li = 0;
    for (int i = 28; i >= 0; i--) {
        if (length >= len_base[i]) { li = i; break; }
    }
    if (!bw_fixed_lit(bw, 257 + li)) return 0;
    if (len_ext[li] > 0 && !bw_put_lsb(bw, (uint32_t)(length - len_base[li]), len_ext[li])) return 0;

    int di = 0;
    for (int i = 29; i >= 0; i--) {
        if (dist >= dist_base[i]) { di = i; break; }
    }
    if (!bw_put_msb(bw, (uint32_t)di, 5)) return 0;
    if (dist_ext[di] > 0 && !bw_put_lsb(bw, (uint32_t)(dist - dist_base[di]), dist_ext[di])) return 0;
    return 1;
}

static uint8_t *zlib_compress_fixed(const uint8_t *data, size_t len, size_t *out_len) {
    BitWriter bw = { NULL, 0, 0, 0, 0 };
    if (!bw_reserve(&bw, len / 4 + 1024)) return NULL;

    /* Zlib header: CM=8, CINFO=7 (32K window), FLEVEL=0, valid check bits */
    bw.buf[bw.len++] = 0x78;
    bw.buf[bw.len++] = 0x01;

    /* Single final fixed-Huffman DEFLATE block: BFINAL=1, BTYPE=01 (LSB first). */
    if (!bw_put_lsb(&bw, 1u, 1) || !bw_put_lsb(&bw, 1u, 2)) {
        free(bw.buf);
        return NULL;
    }

    const int hbits = 16;
    const size_t hmask = (1u << hbits) - 1u;
    int32_t *htab = (int32_t *)malloc((hmask + 1u) * sizeof(int32_t));
    if (!htab) { free(bw.buf); return NULL; }
    memset(htab, 0xFF, (hmask + 1u) * sizeof(int32_t));

    size_t i = 0;
    while (i < len) {
        int best_len = 0;
        int best_dist = 0;

        /* Fast RLE check against distance=1 or distance=3 (ideal for Sub-filtered RGB rows). */
        if (i >= 3) {
            int max_l = (int)((len - i) < 258 ? (len - i) : 258);
            if (max_l >= 3) {
                int l3 = 0;
                while (l3 < max_l && data[i - 3 + l3] == data[i + l3]) l3++;
                if (l3 > best_len) { best_len = l3; best_dist = 3; }
                int l1 = 0;
                while (l1 < max_l && data[i - 1 + l1] == data[i + l1]) l1++;
                if (l1 > best_len) { best_len = l1; best_dist = 1; }
            }
        }

        if (i + 3 <= len && best_len < 64) {
            uint32_t key = ((uint32_t)data[i] << 16) | ((uint32_t)data[i + 1] << 8) | data[i + 2];
            uint32_t h = (key * 2654435761u) >> (32 - hbits);
            int32_t cand = htab[h];
            htab[h] = (int32_t)i;
            if (cand >= 0) {
                size_t dist = i - (size_t)cand;
                if (dist >= 1 && dist <= 32768) {
                    int max_l = (int)((len - i) < 258 ? (len - i) : 258);
                    int mlen = 0;
                    while (mlen < max_l && data[cand + mlen] == data[i + mlen]) mlen++;
                    if (mlen >= 3 && mlen > best_len) {
                        best_len = mlen;
                        best_dist = (int)dist;
                    }
                }
            }
        }

        if (best_len >= 3) {
            if (!bw_fixed_match(&bw, best_len, best_dist)) {
                free(htab); free(bw.buf); return NULL;
            }
            for (int k = 1; k < best_len; k++) {
                if (i + k + 3 <= len) {
                    uint32_t key = ((uint32_t)data[i + k] << 16) | ((uint32_t)data[i + k + 1] << 8) | data[i + k + 2];
                    uint32_t h = (key * 2654435761u) >> (32 - hbits);
                    htab[h] = (int32_t)(i + k);
                }
            }
            i += (size_t)best_len;
        } else {
            if (!bw_fixed_lit(&bw, data[i])) {
                free(htab); free(bw.buf); return NULL;
            }
            i++;
        }
    }
    free(htab);

    if (!bw_fixed_lit(&bw, 256)) { free(bw.buf); return NULL; }
    if (bw.bitcnt > 0) {
        if (!bw_reserve(&bw, 1)) { free(bw.buf); return NULL; }
        bw.buf[bw.len++] = (uint8_t)(bw.bitbuf & 0xFFu);
        bw.bitbuf = 0;
        bw.bitcnt = 0;
    }

    if (!bw_reserve(&bw, 4)) { free(bw.buf); return NULL; }
    wr32be(bw.buf + bw.len, adler32_compute(data, len));
    bw.len += 4;
    *out_len = bw.len;
    return bw.buf;
}

static int write_chunk(FILE *f, const char type[4], const uint8_t *data, uint32_t len) {
    uint8_t hdr[8];
    wr32be(hdr, len);
    memcpy(hdr + 4, type, 4);
    if (fwrite(hdr, 1, 8, f) != 8) return 0;
    if (len > 0 && fwrite(data, 1, len, f) != len) return 0;
    uint32_t crc = crc32_update(0u, (const uint8_t *)type, 4);
    if (len > 0) {
        /* Continue CRC over chunk payload */
        uint32_t c = crc ^ 0xFFFFFFFFu;
        for (uint32_t i = 0; i < len; i++) {
            c = crc_table[(c ^ data[i]) & 0xFFu] ^ (c >> 8);
        }
        crc = c ^ 0xFFFFFFFFu;
    }
    uint8_t cbuf[4];
    wr32be(cbuf, crc);
    return fwrite(cbuf, 1, 4, f) == 4;
}

static int save_rgb_png(const char *path, int w, int h, const uint8_t *rgb) {
    size_t row_bytes = (size_t)w * 3;
    size_t filtered_len = (size_t)h * (row_bytes + 1);
    uint8_t *filtered = (uint8_t *)malloc(filtered_len);
    if (!filtered) return 0;

    for (int y = 0; y < h; y++) {
        const uint8_t *src = rgb + (size_t)y * row_bytes;
        uint8_t *dst = filtered + (size_t)y * (row_bytes + 1);
        dst[0] = 1; /* Sub filter */
        for (size_t x = 0; x < row_bytes; x++) {
            uint8_t left = (x >= 3) ? src[x - 3] : 0;
            dst[1 + x] = (uint8_t)(src[x] - left);
        }
    }

    size_t zlen = 0;
    uint8_t *zbuf = zlib_compress_fixed(filtered, filtered_len, &zlen);
    free(filtered);
    if (!zbuf) return 0;

    FILE *f = fopen(path, "wb");
    if (!f) { free(zbuf); return 0; }

    static const uint8_t sig[8] = { 0x89, 'P', 'N', 'G', 0x0D, 0x0A, 0x1A, 0x0A };
    uint8_t ihdr[13];
    wr32be(ihdr, (uint32_t)w);
    wr32be(ihdr + 4, (uint32_t)h);
    ihdr[8] = 8;  /* bit depth */
    ihdr[9] = 2;  /* RGB */
    ihdr[10] = 0; /* deflate */
    ihdr[11] = 0; /* filter */
    ihdr[12] = 0; /* non-interlaced */

    int ok = (fwrite(sig, 1, 8, f) == 8) &&
             write_chunk(f, "IHDR", ihdr, 13) &&
             write_chunk(f, "IDAT", zbuf, (uint32_t)zlen) &&
             write_chunk(f, "IEND", NULL, 0);

    free(zbuf);
    if (fclose(f) != 0) ok = 0;
    return ok;
}

/* ---- Wallpaper rendering ---- */

static void sample_emblem_premul(
    const uint8_t *rgba,
    uint32_t ew,
    uint32_t eh,
    float u,
    float v,
    float *out_r,
    float *out_g,
    float *out_b,
    float *out_a
) {
    float x = my_clamp(u, 0.0f, (float)(ew - 1));
    float y = my_clamp(v, 0.0f, (float)(eh - 1));
    uint32_t x0 = (uint32_t)x;
    uint32_t y0 = (uint32_t)y;
    uint32_t x1 = (x0 + 1 < ew) ? x0 + 1 : x0;
    uint32_t y1 = (y0 + 1 < eh) ? y0 + 1 : y0;
    float fx = x - (float)x0;
    float fy = y - (float)y0;

    float w00 = (1.0f - fx) * (1.0f - fy);
    float w10 = fx * (1.0f - fy);
    float w01 = (1.0f - fx) * fy;
    float w11 = fx * fy;

    const uint8_t *p00 = rgba + ((size_t)y0 * ew + x0) * 4;
    const uint8_t *p10 = rgba + ((size_t)y0 * ew + x1) * 4;
    const uint8_t *p01 = rgba + ((size_t)y1 * ew + x0) * 4;
    const uint8_t *p11 = rgba + ((size_t)y1 * ew + x1) * 4;

    float a00 = p00[3] / 255.0f, a10 = p10[3] / 255.0f;
    float a01 = p01[3] / 255.0f, a11 = p11[3] / 255.0f;

    *out_a = a00 * w00 + a10 * w10 + a01 * w01 + a11 * w11;
    *out_r = (p00[0] * a00) * w00 + (p10[0] * a10) * w10 +
             (p01[0] * a01) * w01 + (p11[0] * a11) * w11;
    *out_g = (p00[1] * a00) * w00 + (p10[1] * a10) * w10 +
             (p01[1] * a01) * w01 + (p11[1] * a11) * w11;
    *out_b = (p00[2] * a00) * w00 + (p10[2] * a10) * w10 +
             (p01[2] * a01) * w01 + (p11[2] * a11) * w11;
}

static float mod_centered_abs(float val, float period) {
    float q = val / period;
    int qi = (q >= 0.0f) ? (int)(q + 0.5f) : (int)(q - 0.5f);
    return my_abs(val - (float)qi * period);
}

static void render_wallpaper(
    uint8_t *rgb,
    int w,
    int h,
    const uint8_t *emblem,
    uint32_t ew,
    uint32_t eh
) {
    int min_dim = (w < h) ? w : h;
    float cx = (float)w * 0.5f;
    float cy = (float)h * 0.47f;
    float inv_rx = 1.0f / ((float)w * 0.58f);
    float inv_ry = 1.0f / ((float)h * 0.62f);

    float cell = my_clamp((float)min_dim * 0.085f, 48.0f, 112.0f);

    float logo_h = (float)h * 0.37f;
    float max_h_from_w = (float)w * 0.46f * ((float)eh / (float)ew);
    if (max_h_from_w < logo_h) logo_h = max_h_from_w;
    float logo_w = logo_h * ((float)ew / (float)eh);
    float lx0 = cx - logo_w * 0.5f;
    float ly0 = cy - logo_h * 0.5f;
    float inv_lw = (float)(ew - 1) / (logo_w > 1.0f ? logo_w : 1.0f);
    float inv_lh = (float)(eh - 1) / (logo_h > 1.0f ? logo_h : 1.0f);
    float halo_r = logo_h * 0.68f;

    /* Corner accent dash geometry */
    int mx = (int)((float)w * 0.038f);
    int my = (int)((float)h * 0.058f);
    if (mx < 16) mx = 16;
    if (my < 16) my = 16;
    int dash_len = (int)((float)min_dim * 0.042f);
    if (dash_len < 28) dash_len = 28;
    if (dash_len > 72) dash_len = 72;
    int dash_h = (int)((float)min_dim * 0.0032f + 0.5f);
    if (dash_h < 3) dash_h = 3;
    if (dash_h > 6) dash_h = 6;

    const float perp_scale = 0.89442719f; /* 1 / sqrt(1 + 0.5^2) */

    for (int y = 0; y < h; y++) {
        float dy = (float)y - cy;
        float ny = dy * inv_ry;
        float ny2 = ny * ny;
        uint8_t *row = rgb + (size_t)y * w * 3;
        int in_emblem_y = ((float)y >= ly0 && (float)y < ly0 + logo_h);
        int in_tl_y = (y >= my && y < my + dash_h);
        int in_br_y = (y >= h - my - dash_h && y < h - my);

        for (int x = 0; x < w; x++) {
            float dx = (float)x - cx;
            float nx = dx * inv_rx;
            float d = my_sqrt(nx * nx + ny2);
            if (d > 1.0f) d = 1.0f;
            float t = 1.0f - d;
            float smooth = t * t * (3.0f - 2.0f * t);

            /* Corner #0A0E1B -> Center #121A33 */
            float r = 10.0f + 8.0f * smooth;
            float g = 14.0f + 12.0f * smooth;
            float b = 27.0f + 24.0f * smooth;

            /* 2:1 isometric diamond grid */
            float u = dx * 0.5f + dy;
            float v = dx * 0.5f - dy;
            float du = mod_centered_abs(u, cell) * perp_scale;
            float dv = mod_centered_abs(v, cell) * perp_scale;
            float line = 1.0f - my_clamp(du < dv ? du : dv, 0.0f, 1.0f);
            if (line > 0.0f) {
                float fade = 0.35f + 0.65f * smooth;
                float a = line * fade;
                r += 9.0f * a;
                g += 12.0f * a;
                b += 22.0f * a;
            }

            /* Centered isometric diamond halo behind emblem */
            float au = my_abs(u);
            float av = my_abs(v);
            float dm = (au > av) ? au : av;
            if (dm < halo_r) {
                float hf = (1.0f - dm / halo_r);
                r += 5.0f * hf;
                g += 7.0f * hf;
                b += 14.0f * hf;
            }
            float halo_edge = my_abs(dm - halo_r) * perp_scale;
            if (halo_edge < 1.25f) {
                float ea = 1.0f - my_clamp(halo_edge / 1.25f, 0.0f, 1.0f);
                r += 16.0f * ea;
                g += 20.0f * ea;
                b += 40.0f * ea;
            }

            /* Corner accent dashes: mint top-left (#5CEEC2), violet bottom-right (#8962FD) */
            if (in_tl_y && x >= mx && x < mx + dash_len) {
                r = 92.0f; g = 238.0f; b = 194.0f;
            } else if (in_br_y && x >= w - mx - dash_len && x < w - mx) {
                r = 137.0f; g = 98.0f; b = 253.0f;
            }

            /* Emblem composite in premultiplied alpha */
            if (in_emblem_y && (float)x >= lx0 && (float)x < lx0 + logo_w) {
                float er, eg, eb, ea;
                sample_emblem_premul(
                    emblem, ew, eh,
                    ((float)x - lx0) * inv_lw,
                    ((float)y - ly0) * inv_lh,
                    &er, &eg, &eb, &ea
                );
                if (ea > 0.001f) {
                    float inv_a = 1.0f - ea;
                    r = er + r * inv_a;
                    g = eg + g * inv_a;
                    b = eb + b * inv_a;
                }
            }

            int ri = (int)(r + 0.5f);
            int gi = (int)(g + 0.5f);
            int bi = (int)(b + 0.5f);
            row[x * 3 + 0] = (uint8_t)(ri < 0 ? 0 : (ri > 255 ? 255 : ri));
            row[x * 3 + 1] = (uint8_t)(gi < 0 ? 0 : (gi > 255 ? 255 : gi));
            row[x * 3 + 2] = (uint8_t)(bi < 0 ? 0 : (bi > 255 ? 255 : bi));
        }
    }
}

int main(int argc, char **argv) {
    if (argc != 5) {
        fprintf(stderr, "usage: %s <emblem.png> <out.png> <width> <height>\n", argv[0]);
        return 2;
    }
    int w = atoi(argv[3]);
    int h = atoi(argv[4]);
    if (w < MIN_DIM) w = MIN_DIM;
    if (w > MAX_DIM) w = MAX_DIM;
    if (h < MIN_DIM) h = MIN_DIM;
    if (h > MAX_DIM) h = MAX_DIM;

    uint32_t ew = 0, eh = 0;
    uint8_t *emblem = NULL;
    if (!load_emblem_png(argv[1], &ew, &eh, &emblem)) {
        fprintf(stderr, "failed to decode emblem PNG: %s\n", argv[1]);
        return 1;
    }

    uint8_t *rgb = (uint8_t *)malloc((size_t)w * h * 3);
    if (!rgb) {
        free(emblem);
        fprintf(stderr, "out of memory allocating %dx%d canvas\n", w, h);
        return 1;
    }

    render_wallpaper(rgb, w, h, emblem, ew, eh);
    free(emblem);

    int ok = save_rgb_png(argv[2], w, h, rgb);
    free(rgb);
    if (!ok) {
        fprintf(stderr, "failed to write output PNG: %s\n", argv[2]);
        return 1;
    }
    return 0;
}
