/*
 * init — the first user process (PID 1).
 *
 * Starts the user shell and reaps every process that gets orphaned (their
 * parent exited first, so the kernel re-parents them to init). When the shell
 * exits, init exits too and the kernel console takes over.
 */
#include <stdio.h>
#include <unistd.h>
#include <signal.h>
#include <sys/wait.h>

int main(void) {
    /* Like a real init, ignore terminal signals: Ctrl-C must never kill PID 1.
       (The shell inherits this and resets it for the jobs it starts.) */
    signal(SIGINT, SIG_IGN);
    signal(SIGTSTP, SIG_IGN);
    signal(SIGQUIT, SIG_IGN);
    printf("init: starting user shell (PID %d)\n", getpid());

    int sh = fork();
    if (sh == 0) {
        char *argv[] = { "sh", NULL };
        execv("/sh.elf", argv);
        printf("init: cannot start /sh.elf\n");
        _exit(127);
    }
    if (sh < 0) {
        printf("init: fork failed\n");
        return 1;
    }

    for (;;) {
        int status;
        int pid = wait(&status);
        if (pid < 0 || pid == sh) {
            break;
        }
    }
    printf("init: shell exited\n");
    return 0;
}
