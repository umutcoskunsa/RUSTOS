#ifndef _ARPA_INET_H
#define _ARPA_INET_H

#include <netinet/in.h>

/* "a.b.c.d" -> address in network byte order, or 0xFFFFFFFF if invalid */
unsigned int inet_addr(const char *s);

#endif /* _ARPA_INET_H */
