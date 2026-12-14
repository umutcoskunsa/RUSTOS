/* ls — list a directory (default: the current one). */
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    static char buf[4096];
    int status = 0;
    int first = 1;
    for (int i = 1; i < argc || first; i++, first = 0) {
        const char *path = i < argc ? argv[i] : "";
        long n = listdir(path, buf, sizeof(buf));
        if (n < 0) {
            printf("ls: cannot access '%s'\n", path);
            status = 1;
            continue;
        }
        if (argc > 2) printf("%s:\n", path);
        write(1, buf, n);
    }
    return status;
}
