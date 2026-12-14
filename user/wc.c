/* wc — count the bytes and lines of files (or standard input). */
#include <stdio.h>
#include <unistd.h>
#include <fcntl.h>

static int count(int fd, const char *name) {
    static char buf[8192];
    long bytes = 0, lines = 0, n;
    while ((n = read(fd, buf, sizeof(buf))) > 0) {
        bytes += n;
        for (long i = 0; i < n; i++) lines += buf[i] == '\n';
    }
    printf("%ld %ld %s\n", lines, bytes, name);
    return n < 0;
}

int main(int argc, char **argv) {
    if (argc < 2) return count(0, "");
    int status = 0;
    for (int i = 1; i < argc; i++) {
        int fd = open(argv[i], O_RDONLY);
        if (fd < 0) {
            printf("wc: %s: no such file\n", argv[i]);
            status = 1;
            continue;
        }
        status |= count(fd, argv[i]);
        close(fd);
    }
    return status;
}
