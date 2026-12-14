/*
 * inet.c — IPv4 address helpers for MYNEWOS libc
 */
#include <arpa/inet.h>

unsigned int inet_addr(const char *s) {
    unsigned char bytes[4];
    for (int i = 0; i < 4; i++) {
        unsigned int part = 0;
        int digits = 0;
        while (*s >= '0' && *s <= '9') {
            part = part * 10 + (unsigned int)(*s++ - '0');
            if (++digits > 3 || part > 255) return 0xFFFFFFFFu;
        }
        if (digits == 0) return 0xFFFFFFFFu;
        if (i < 3 && *s++ != '.') return 0xFFFFFFFFu;
        bytes[i] = (unsigned char)part;
    }
    if (*s) return 0xFFFFFFFFu;
    /* In memory the address is a.b.c.d: that is network byte order */
    unsigned int out;
    unsigned char *p = (unsigned char *)&out;
    for (int i = 0; i < 4; i++) p[i] = bytes[i];
    return out;
}
