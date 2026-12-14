/* waittest — checks wait/waitpid semantics, pipe EOF and kill. Prints
   "WAITTEST: PASS" on success. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <signal.h>
#include <sys/wait.h>

static int failures = 0;

static void check(int ok, const char *what) {
    if (!ok) {
        printf("WAITTEST: FAIL: %s\n", what);
        failures++;
    }
}

static void spin(int rounds) {
    for (int i = 0; i < rounds; i++) sched_yield();
}

int main(void) {
    int status;

    /* 1. Children exit with distinct codes; reap them by PID in reverse order */
    int pids[4];
    for (int i = 0; i < 4; i++) {
        pids[i] = fork();
        if (pids[i] == 0) exit(10 + i);
        check(pids[i] > 0, "fork");
    }
    for (int i = 3; i >= 0; i--) {
        int r = waitpid(pids[i], &status, 0);
        check(r == pids[i], "waitpid returns the child pid");
        check(WIFEXITED(status) && WEXITSTATUS(status) == 10 + i, "exit code delivered");
    }

    /* 2. No children left */
    check(wait(&status) == -1, "wait with no children fails");

    /* 3. WNOHANG on a running child, then a blocking wait */
    int slow = fork();
    if (slow == 0) {
        spin(50);
        exit(7);
    }
    check(waitpid(slow, &status, WNOHANG) == 0, "WNOHANG returns 0 while child runs");
    check(waitpid(slow, &status, 0) == slow && WEXITSTATUS(status) == 7, "blocking waitpid");

    /* 4. Pipe EOF: the reader sees 0 once the only writer has exited */
    int fds[2];
    check(pipe(fds) == 0, "pipe");
    int writer = fork();
    if (writer == 0) {
        close(fds[0]);
        write(fds[1], "abc", 3);
        exit(0);
    }
    close(fds[1]);
    char buf[16];
    int total = 0;
    long n;
    while ((n = read(fds[0], buf + total, sizeof(buf) - 1 - total)) > 0) total += n;
    buf[total] = '\0';
    check(n == 0, "read returns 0 at EOF");
    check(strcmp(buf, "abc") == 0, "pipe data intact");
    close(fds[0]);
    waitpid(writer, &status, 0);

    /* 5. kill: the status reports signal 9 */
    int victim = fork();
    if (victim == 0) {
        for (;;) sched_yield();
    }
    spin(5);
    check(kill(victim, SIGKILL) == 0, "kill");
    check(waitpid(victim, &status, 0) == victim, "reap killed child");
    check(WIFSIGNALED(status) && WTERMSIG(status) == 9, "killed by signal 9");

    if (failures == 0) {
        printf("WAITTEST: PASS\n");
        return 0;
    }
    printf("WAITTEST: %d failure(s)\n", failures);
    return 1;
}
