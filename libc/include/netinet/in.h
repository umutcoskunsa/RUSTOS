#ifndef _NETINET_IN_H
#define _NETINET_IN_H

#include <sys/socket.h>

#define INADDR_ANY       0x00000000u
#define INADDR_LOOPBACK  0x7F000001u

struct in_addr {
    unsigned int s_addr; /* network byte order */
};

struct sockaddr_in {
    unsigned short sin_family;
    unsigned short sin_port;   /* network byte order */
    struct in_addr sin_addr;
    char sin_zero[8];
};

static inline unsigned short htons(unsigned short v) { return (unsigned short)((v << 8) | (v >> 8)); }
static inline unsigned short ntohs(unsigned short v) { return htons(v); }
static inline unsigned int htonl(unsigned int v) {
    return (v >> 24) | ((v >> 8) & 0xFF00u) | ((v << 8) & 0xFF0000u) | (v << 24);
}
static inline unsigned int ntohl(unsigned int v) { return htonl(v); }

#endif /* _NETINET_IN_H */
