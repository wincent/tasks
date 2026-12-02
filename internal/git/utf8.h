#ifndef TASK_UTF8_H
#define TASK_UTF8_H

#include <stddef.h>

// Some system iconv implementations accept historical UTF-8 outside Unicode's
// scalar range even with strict conversion enabled. Keep the UTF-8 boundary
// valid independently of that host behavior; noncharacters remain valid.
static inline int task_encoding_valid_utf8(const char *data, size_t size) {
    const unsigned char *bytes = (const unsigned char *)data;
    size_t i = 0;
    while (i < size) {
        unsigned char lead = bytes[i++], low = 0x80, high = 0xbf;
        size_t continuation;
        if (lead <= 0x7f) continue;
        if (lead >= 0xc2 && lead <= 0xdf) continuation = 1;
        else if (lead >= 0xe0 && lead <= 0xef) {
            continuation = 2;
            if (lead == 0xe0) low = 0xa0;
            if (lead == 0xed) high = 0x9f;
        } else if (lead >= 0xf0 && lead <= 0xf4) {
            continuation = 3;
            if (lead == 0xf0) low = 0x90;
            if (lead == 0xf4) high = 0x8f;
        } else return 0;
        if (continuation > size - i || bytes[i] < low || bytes[i] > high) return 0;
        i++;
        while (--continuation) {
            if (bytes[i] < 0x80 || bytes[i] > 0xbf) return 0;
            i++;
        }
    }
    return 1;
}

#endif
