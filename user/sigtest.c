/* sigtest — checks signal handlers, default actions, SIG_IGN, EINTR,
   stop/continue, SIGPIPE, process groups and SIGCHLD.
   Prints "SIGTEST: PASS" on success. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <signal.h>
#include <sys/wait.h>

static int failures = 0;

static void check(int ok, const char *what) {
    if (!ok) {
        printf("SIGTEST: FAIL: %s\n", what);
        failures++;
    }
}

static void sleep_ms(long ms) {
    long start = getticks();
    while (getticks() - start < ms) sched_yield();
}

static volatile sig_atomic_t got = 0;
static volatile sig_atomic_t got_sig = 0;
static volatile double handler_result = 0;

static void on_signal(int sig) {
    got++;
    got_sig = sig;
    /* Use the FPU/SSE registers inside the handler */
    double x = 0;
    for (int i = 1; i <= 10; i++) x += i * 0.25;
    handler_result = x;
}

static volatile sig_atomic_t chld = 0;
static void on_chld(int sig) { (void)sig; chld++; }

/* Fork a child that runs `body`; the child reports readiness on a pipe first
   so the parent never signals it too early. */
static int start_child(void (*body)(int ready_fd)) {
    int fds[2];
    pipe(fds);
    int pid = fork();
    if (pid == 0) {
        close(fds[0]);
        body(fds[1]);
        exit(0);
    }
    close(fds[1]);
    char c;
    read(fds[0], &c, 1);
    close(fds[0]);
    return pid;
}

static void spin_until_signal(int ready_fd) {
    got = 0; /* inherited from the parent's earlier tests */
    signal(SIGUSR1, on_signal);
    write(ready_fd, "r", 1);
    while (!got) { /* no syscalls: delivery must come from the timer path */ }
    exit(got_sig == SIGUSR1 ? 0 : 1);
}

static void just_spin(int ready_fd) {
    write(ready_fd, "r", 1);
    volatile unsigned long n = 0;
    for (;;) n++;
}

static void ignore_term(int ready_fd) {
    signal(SIGTERM, SIG_IGN);
    write(ready_fd, "r", 1);
    sleep_ms(100);
    exit(3); /* survived SIGTERM */
}

static void interrupted_read(int ready_fd) {
    int fds[2];
    pipe(fds); /* we keep the write end open, so read() would block forever */
    got = 0;
    signal(SIGUSR1, on_signal);
    write(ready_fd, "r", 1);
    char buf[4];
    long n = read(fds[0], buf, sizeof(buf));
    exit(n == -1 && got == 1 ? 4 : 5);
}

static void write_to_closed_pipe(int ready_fd) {
    int fds[2];
    pipe(fds);
    close(fds[0]);
    write(ready_fd, "r", 1);
    write(fds[1], "x", 1); /* no reader: SIGPIPE */
    exit(0);
}

int main(void) {
    int status;

    /* 1. A handler runs on raise() and the interrupted code continues intact */
    signal(SIGUSR1, on_signal);
    volatile double d = 1.5;
    long a = 0;
    for (int i = 0; i < 100; i++) a += i;
    raise(SIGUSR1);
    for (int i = 0; i < 100; i++) a += i;
    check(got == 1 && got_sig == SIGUSR1, "handler runs");
    check(a == 9900, "registers survive a handler");
    check(d * 2 == 3.0 && handler_result == 13.75, "FPU state survives a handler");

    /* 2. Delivery to a process spinning in user mode (timer path) */
    int pid = start_child(spin_until_signal);
    kill(pid, SIGUSR1);
    check(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "signal interrupts a user-mode loop");

    /* 3. Default action of SIGTERM terminates */
    pid = start_child(just_spin);
    kill(pid, SIGTERM);
    check(waitpid(pid, &status, 0) == pid && WIFSIGNALED(status) && WTERMSIG(status) == SIGTERM,
          "SIGTERM terminates");

    /* 4. SIG_IGN */
    pid = start_child(ignore_term);
    kill(pid, SIGTERM);
    check(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 3,
          "ignored SIGTERM");

    /* 5. A signal interrupts a blocking read with EINTR */
    pid = start_child(interrupted_read);
    sleep_ms(30);
    kill(pid, SIGUSR1);
    check(waitpid(pid, &status, 0) == pid && WEXITSTATUS(status) == 4, "read interrupted (EINTR)");

    /* 6. SIGSTOP / SIGCONT with waitpid(WUNTRACED) */
    pid = start_child(just_spin);
    kill(pid, SIGSTOP);
    check(waitpid(pid, &status, WUNTRACED) == pid && WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP,
          "WUNTRACED reports the stop");
    kill(pid, SIGCONT);
    kill(pid, SIGKILL);
    check(waitpid(pid, &status, 0) == pid && WTERMSIG(status) == SIGKILL, "continued then killed");

    /* 7. SIGPIPE */
    pid = start_child(write_to_closed_pipe);
    check(waitpid(pid, &status, 0) == pid && WIFSIGNALED(status) && WTERMSIG(status) == SIGPIPE,
          "SIGPIPE on a pipe without readers");

    /* 8. Signalling a whole process group */
    int first = start_child(just_spin);
    setpgid(first, first);
    int second = start_child(just_spin);
    setpgid(second, first);
    check(getpgid(second) == first, "setpgid/getpgid");
    kill(-first, SIGTERM);
    int reaped = 0;
    for (int i = 0; i < 2; i++) {
        int r = waitpid(-1, &status, 0);
        if ((r == first || r == second) && WTERMSIG(status) == SIGTERM) reaped++;
    }
    check(reaped == 2, "kill(-pgid) reaches the whole group");

    /* 9. SIGCHLD handler */
    signal(SIGCHLD, on_chld);
    pid = fork();
    if (pid == 0) exit(0);
    while (waitpid(pid, &status, 0) != pid) { /* EINTR: the SIGCHLD handler ran */ }
    check(chld >= 1, "SIGCHLD delivered");

    if (failures == 0) {
        printf("SIGTEST: PASS\n");
        return 0;
    }
    printf("SIGTEST: %d failure(s)\n", failures);
    return 1;
}
