/* memtest — checks demand paging, copy-on-write fork and file-backed mmap.
   Prints "MEMTEST: PASS" on success. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/wait.h>

#define MB (1024L * 1024L)
#define PAGE 4096L

static int failures = 0;

static void check(int ok, const char *what) {
    if (!ok) {
        printf("MEMTEST: FAIL: %s\n", what);
        failures++;
    }
}

/* Recurse with ~1 KiB frames to use about n KiB of stack */
static int deep(int n) {
    volatile char pad[1024];
    pad[0] = (char)n;
    pad[1023] = 1;
    if (n == 0) return 0;
    return pad[1023] + deep(n - 1);
}

int main(void) {
    int status;

    /* 1. Anonymous mmap is lazy: reserving 64 MiB costs (almost) nothing */
    long f0 = frames_used();
    char *big = mmap(NULL, 64 * MB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(big != MAP_FAILED, "mmap 64 MiB");
    long f1 = frames_used();
    check(f1 - f0 < 8, "reserving 64 MiB allocates no pages");
    for (long i = 0; i < 256; i++) big[i * PAGE] = 1;
    long f2 = frames_used();
    check(f2 - f1 >= 256 && f2 - f1 < 256 + 16, "touching 256 pages allocates about 256 frames");
    check(big[300 * PAGE] == 0, "untouched pages read as zero");
    check(munmap(big, 64 * MB) == 0, "munmap");
    check(frames_used() <= f1 + 4, "munmap returns the frames");

    /* 2. The brk heap is lazy too */
    f0 = frames_used();
    char *heap = malloc(32 * MB);
    check(heap != NULL, "malloc 32 MiB");
    check(frames_used() - f0 < 8, "malloc of untouched memory allocates no pages");
    memset(heap, 7, MB);
    check(heap[MB - 1] == 7, "heap memory works");
    free(heap);

    /* 3. fork shares memory copy-on-write */
    long size = 4 * MB;
    char *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(data, 'A', size);
    int fds[2];
    pipe(fds);
    f0 = frames_used();
    int child = fork();
    if (child == 0) {
        close(fds[0]);
        data[0] = 'B';                       /* breaks sharing for one page */
        char msg[3] = { data[0], data[PAGE], data[size - 1] };
        write(fds[1], msg, 3);
        exit(7);
    }
    check(frames_used() - f0 < 64, "fork does not copy 1024 pages");
    close(fds[1]);
    char msg[4] = { 0 };
    read(fds[0], msg, 3);
    close(fds[0]);
    check(strcmp(msg, "BAA") == 0, "child sees shared data and its own write");
    check(waitpid(child, &status, 0) == child && WEXITSTATUS(status) == 7, "child exit code");
    check(data[0] == 'A', "child's write is invisible to the parent");
    /* The child is gone, so the parent is the last user of every page:
       writing must not allocate copies */
    f0 = frames_used();
    memset(data, 'C', size);
    check(frames_used() - f0 < 16, "last user of a COW page reuses it");
    munmap(data, size);

    /* 4. File-backed mmap of the 1.5 MB big.txt (100-byte lines) */
    int fd = open("/big.txt", O_RDONLY);
    check(fd >= 0, "open big.txt");
    char *file = mmap(NULL, 1500000, PROT_READ, MAP_PRIVATE, fd, 0);
    char *tail = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, fd, 3 * PAGE);
    close(fd); /* the mappings keep the file open */
    check(file != MAP_FAILED && tail != MAP_FAILED, "mmap big.txt");
    long lines = 0;
    for (long i = 0; i < 1500000; i++) lines += file[i] == '\n';
    check(lines == 15000, "mapped file has 15000 lines");
    check(file[99] == '\n' && file[100] == 'x', "mapped file contents");
    check(tail[11] == '\n' && tail[12] == 'x', "mapping at an offset");
    file[0] = 'Z'; /* private: must not reach the file */
    fd = open("/big.txt", O_RDONLY);
    char first = 0;
    read(fd, &first, 1);
    close(fd);
    check(first == 'x', "writes to a private mapping stay private");
    munmap(file, 1500000);
    munmap(tail, PAGE);

    /* 5. The stack grows on demand past the old 1 MiB limit */
    check(deep(3000) == 3000, "3 MiB of stack");

    /* 6. Touching an unmapped page kills the process */
    child = fork();
    if (child == 0) {
        char *m = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        m[0] = 1;
        munmap(m, PAGE);
        m[0] = 2;
        exit(0);
    }
    check(waitpid(child, &status, 0) == child && WIFSIGNALED(status) && WTERMSIG(status) == 11,
          "access after munmap is a segfault");

    if (failures == 0) {
        printf("MEMTEST: PASS\n");
        return 0;
    }
    printf("MEMTEST: %d failure(s)\n", failures);
    return 1;
}
