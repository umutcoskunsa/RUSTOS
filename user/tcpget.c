/* tcpget <ip> <port> [path] — fetch a path over HTTP/1.0 and report the
   status, body size and a checksum (sum of body bytes). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <arpa/inet.h>

int main(int argc, char **argv) {
    if (argc < 3) {
        printf("usage: tcpget <ip> <port> [path]\n");
        return 1;
    }
    const char *path = argc > 3 ? argv[3] : "/";

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(atoi(argv[2]));
    addr.sin_addr.s_addr = inet_addr(argv[1]);

    int s = socket(AF_INET, SOCK_STREAM, 0);
    if (s < 0 || connect(s, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        printf("tcpget: cannot connect to %s:%s\n", argv[1], argv[2]);
        return 1;
    }

    char req[256];
    int len = snprintf(req, sizeof(req), "GET %s HTTP/1.0\r\nHost: %s\r\n\r\n", path, argv[1]);
    write(s, req, len);

    /* Collect the header, then count and checksum the body */
    static char buf[4096];
    char head[1024];
    int head_len = 0, in_body = 0;
    long body = 0;
    unsigned long sum = 0;
    char first[64] = "";
    long n;
    while ((n = read(s, buf, sizeof(buf))) > 0) {
        long i = 0;
        while (!in_body && i < n) {
            if (head_len < (int)sizeof(head) - 1) head[head_len++] = buf[i];
            i++;
            head[head_len] = '\0';
            if (head_len >= 4 && strcmp(head + head_len - 4, "\r\n\r\n") == 0) in_body = 1;
        }
        for (; i < n; i++) {
            if (body < (long)sizeof(first) - 1) {
                first[body] = buf[i] == '\n' ? '\0' : buf[i];
                first[body + 1] = '\0';
            }
            sum += (unsigned char)buf[i];
            body++;
        }
    }
    close(s);

    int status = 0;
    if (strncmp(head, "HTTP/1.", 7) == 0) status = atoi(head + 9);
    printf("tcpget: status=%d body=%ld sum=%lu\n", status, body, sum);
    printf("tcpget: body starts: %s\n", first);
    return status == 200 ? 0 : 1;
}
