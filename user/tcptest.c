/* tcptest — TCP over loopback (127.0.0.1): refused connections, a 256 KiB
   echo checked byte for byte, and graceful close. Prints "TCPTEST: PASS". */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <netinet/in.h>

#define CHUNK 4096
#define CHUNKS 64

static int failures = 0;

static void check(int ok, const char *what) {
    if (!ok) {
        printf("TCPTEST: FAIL: %s\n", what);
        failures++;
    }
}

static struct sockaddr_in loopback(int port) {
    struct sockaddr_in a;
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return a;
}

static int write_all(int fd, const char *buf, long len) {
    while (len > 0) {
        long n = write(fd, buf, len);
        if (n <= 0) return -1;
        buf += n;
        len -= n;
    }
    return 0;
}

static int read_exact(int fd, char *buf, long len) {
    while (len > 0) {
        long n = read(fd, buf, len);
        if (n <= 0) return -1;
        buf += n;
        len -= n;
    }
    return 0;
}

static void echo_server(int ready_fd) {
    int ls = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = loopback(9000);
    if (bind(ls, (struct sockaddr *)&a, sizeof(a)) < 0 || listen(ls, 4) < 0) exit(2);
    write(ready_fd, "r", 1);
    int c = accept(ls, NULL, NULL);
    if (c < 0) exit(3);
    static char buf[CHUNK];
    long n;
    while ((n = read(c, buf, sizeof(buf))) > 0) {
        if (write_all(c, buf, n) < 0) exit(4);
    }
    close(c);
    close(ls);
    exit(n == 0 ? 0 : 5); /* 0 = saw the client's FIN */
}

int main(void) {
    /* 1. Nothing listens on port 9: the connection is refused (RST) */
    int s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in closed = loopback(9);
    check(connect(s, (struct sockaddr *)&closed, sizeof(closed)) < 0, "connect to a closed port fails");
    close(s);

    /* 2. Echo 256 KiB through a server in a child process */
    int ready[2];
    pipe(ready);
    int pid = fork();
    if (pid == 0) {
        close(ready[0]);
        echo_server(ready[1]);
    }
    close(ready[1]);
    char c;
    read(ready[0], &c, 1);
    close(ready[0]);

    s = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = loopback(9000);
    check(connect(s, (struct sockaddr *)&a, sizeof(a)) == 0, "connect to the echo server");

    static char out[CHUNK], in[CHUNK];
    int mismatches = 0;
    for (int i = 0; i < CHUNKS; i++) {
        for (int k = 0; k < CHUNK; k++) out[k] = (char)((i * 31 + k * 7) & 0xFF);
        if (write_all(s, out, CHUNK) < 0 || read_exact(s, in, CHUNK) < 0) {
            check(0, "echo transfer");
            break;
        }
        if (memcmp(in, out, CHUNK) != 0) mismatches++;
    }
    check(mismatches == 0, "echoed data matches");

    /* 3. Closing our end delivers EOF to the server, which then exits cleanly */
    close(s);
    int status;
    check(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "server saw a clean close");

    if (failures == 0) {
        printf("TCPTEST: PASS (%d KiB echoed)\n", CHUNK * CHUNKS / 1024);
        return 0;
    }
    printf("TCPTEST: %d failure(s)\n", failures);
    return 1;
}
