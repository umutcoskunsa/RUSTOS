#ifndef _SYS_SOCKET_H
#define _SYS_SOCKET_H

/* TCP over IPv4 only: socket(AF_INET, SOCK_STREAM, 0) */
#define AF_INET     2
#define PF_INET     AF_INET
#define SOCK_STREAM 1

typedef unsigned int socklen_t;

struct sockaddr {
    unsigned short sa_family;
    char sa_data[14];
};

int socket(int domain, int type, int protocol);
int bind(int fd, const struct sockaddr *addr, socklen_t len);
int listen(int fd, int backlog);
int accept(int fd, struct sockaddr *addr, socklen_t *len);
int connect(int fd, const struct sockaddr *addr, socklen_t len);

#endif /* _SYS_SOCKET_H */
