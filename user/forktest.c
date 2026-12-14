/* forktest — checks that fork copies the address space (and that the copies
   are isolated), that exec replaces the program with argv intact, and that
   dup2 redirection reaches exec'd programs. Prints "FORKTEST: PASS". */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>

static int failures = 0;
static int global = 1;

static void check(int ok, const char *what) {
    if (!ok) {
        printf("FORKTEST: FAIL: %s\n", what);
        failures++;
    }
}

/* Read everything from fd into buf (NUL-terminated). */
static int slurp(int fd, char *buf, int size) {
    int total = 0;
    long n;
    while (total < size - 1 && (n = read(fd, buf + total, size - 1 - total)) > 0) total += n;
    buf[total] = '\0';
    return total;
}

int main(void) {
    int status;
    char buf[128];

    /* 1. Memory isolation: the child changes its copies, the parent's stay */
    char *heap = malloc(64);
    strcpy(heap, "parent");
    int me = getpid();

    int fds[2];
    check(pipe(fds) == 0, "pipe");
    int child = fork();
    if (child == 0) {
        close(fds[0]);
        global = 2;
        strcpy(heap, "child");
        char msg[64];
        int len = snprintf(msg, sizeof(msg), "%s %d %d", heap, global, getppid() == me);
        write(fds[1], msg, len);
        exit(42);
    }
    close(fds[1]);
    slurp(fds[0], buf, sizeof(buf));
    close(fds[0]);
    check(strcmp(buf, "child 2 1") == 0, "child sees its own copy and its parent");
    check(waitpid(child, &status, 0) == child && WEXITSTATUS(status) == 42, "child exit code");
    check(global == 1, "parent global unchanged");
    check(strcmp(heap, "parent") == 0, "parent heap unchanged");

    /* 2. exec with argv, stdout redirected into a pipe with dup2 */
    check(pipe(fds) == 0, "pipe");
    child = fork();
    if (child == 0) {
        dup2(fds[1], 1);
        close(fds[0]);
        close(fds[1]);
        char *argv[] = { "echo", "exec", "works", NULL };
        execv("/echo.elf", argv);
        _exit(127);
    }
    close(fds[1]);
    slurp(fds[0], buf, sizeof(buf));
    close(fds[0]);
    check(strcmp(buf, "exec works\n") == 0, "exec'd program output");
    check(waitpid(child, &status, 0) == child && WEXITSTATUS(status) == 0, "exec'd program exit code");

    /* 3. exec of a missing program fails and returns to the caller */
    child = fork();
    if (child == 0) {
        char *argv[] = { "nope", NULL };
        execv("/nope.elf", argv);
        _exit(99);
    }
    check(waitpid(child, &status, 0) == child && WEXITSTATUS(status) == 99, "failed exec returns");

    if (failures == 0) {
        printf("FORKTEST: PASS\n");
        return 0;
    }
    printf("FORKTEST: %d failure(s)\n", failures);
    return 1;
}
