/* tcpserve [port] [count] — a tiny HTTP/1.0 server. "GET /" returns a
   greeting, "GET /path" streams that file from disk. Serves `count`
   connections (default: forever). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/socket.h>
#include <netinet/in.h>

static int write_all(int fd, const char *buf, long len) {
    while (len > 0) {
        long n = write(fd, buf, len);
        if (n <= 0) return -1;
        buf += n;
        len -= n;
    }
    return 0;
}

/* Serve one request on connection c; returns the number of body bytes sent */
static long serve(int c, char *path, int *status) {
    static char buf[4096];
    if (strcmp(path, "/") == 0) {
        const char *body = "Hello from MYNEWOS over TCP!\n";
        int len = snprintf(buf, sizeof(buf), "HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n%s",
                           (int)strlen(body), body);
        *status = 200;
        write_all(c, buf, len);
        return (long)strlen(body);
    }
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        const char *msg = "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        *status = 404;
        write_all(c, msg, (long)strlen(msg));
        return 0;
    }
    long size = lseek(fd, 0, 2);
    lseek(fd, 0, 0);
    int len = snprintf(buf, sizeof(buf), "HTTP/1.0 200 OK\r\nContent-Length: %ld\r\n\r\n", size);
    write_all(c, buf, len);
    long sent = 0, n;
    while ((n = read(fd, buf, sizeof(buf))) > 0) {
        if (write_all(c, buf, n) < 0) break;
        sent += n;
    }
    close(fd);
    *status = 200;
    return sent;
}

int main(int argc, char **argv) {
    int port = argc > 1 ? atoi(argv[1]) : 8080;
    int count = argc > 2 ? atoi(argv[2]) : -1;

    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    addr.sin_addr.s_addr = INADDR_ANY;
    if (s < 0 || bind(s, (struct sockaddr *)&addr, sizeof(addr)) < 0 || listen(s, 8) < 0) {
        printf("tcpserve: cannot listen on port %d\n", port);
        return 1;
    }
    printf("tcpserve: listening on port %d\n", port);

    for (int served = 0; count < 0 || served < count; served++) {
        struct sockaddr_in peer;
        socklen_t len = sizeof(peer);
        int c = accept(s, (struct sockaddr *)&peer, &len);
        if (c < 0) continue;

        /* Read the request head (up to the blank line) */
        char req[512];
        int got = 0;
        while (got < (int)sizeof(req) - 1) {
            long n = read(c, req + got, sizeof(req) - 1 - got);
            if (n <= 0) break;
            got += n;
            req[got] = '\0';
            if (strstr(req, "\r\n\r\n")) break;
        }
        req[got] = '\0';

        char path[128] = "/";
        if (strncmp(req, "GET ", 4) == 0) {
            int i = 0;
            for (char *p = req + 4; *p && *p != ' ' && *p != '\r' && i < (int)sizeof(path) - 1; p++) path[i++] = *p;
            path[i] = '\0';
        }
        int status = 0;
        long bytes = serve(c, path, &status);
        close(c);

        unsigned char *ip = (unsigned char *)&peer.sin_addr.s_addr;
        printf("tcpserve: %d.%d.%d.%d GET %s -> %d (%ld bytes)\n", ip[0], ip[1], ip[2], ip[3], path, status, bytes);
    }
    close(s);
    return 0;
}
