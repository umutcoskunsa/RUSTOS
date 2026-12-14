/*
 * sh — the MYNEWOS user shell (runs in Ring 3).
 *
 *   cmd args...        run /cmd.elf (or a path) and wait for it
 *   cmd args... &      run it in the background
 *   cmd ... > file     redirect standard output to a file
 *   cmd1 ... | cmd2    connect two commands with a pipe
 *
 * Job control: every command line runs in its own process group. The
 * foreground job owns the console, so Ctrl-C (SIGINT) and Ctrl-Z (SIGTSTP)
 * reach it and not the shell.
 *
 * Builtins: cd, pwd, whoami, help, exit, jobs, fg, bg, kill.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <signal.h>
#include <sys/wait.h>

#define MAX_LINE 256
#define MAX_ARGS 16
#define MAX_JOBS 8

struct job {
    int used;
    int pgid;
    int pids[2];
    char names[2][32];
    int npids;
    int alive;    /* processes not yet reaped */
    int stopped;
    char cmd[64];
};

static struct job jobs[MAX_JOBS];
static int shell_pgid;

/* Commands without a '/' are looked up in the root directory, with ".elf" added
   when the name has no extension. */
static void resolve(const char *name, char *out, size_t size) {
    const char *ext = strchr(name, '.') ? "" : ".elf";
    if (strchr(name, '/')) {
        snprintf(out, size, "%s%s", name, ext);
    } else {
        snprintf(out, size, "/%s%s", name, ext);
    }
}

/* Split `line` in place into words; returns the word count. */
static int split(char *line, char **words, int max) {
    int n = 0;
    char *p = line;
    while (*p && n < max - 1) {
        while (*p == ' ' || *p == '\t') *p++ = '\0';
        if (!*p) break;
        words[n++] = p;
        while (*p && *p != ' ' && *p != '\t') p++;
    }
    words[n] = NULL;
    return n;
}

static int job_number(struct job *j) { return (int)(j - jobs) + 1; }

static struct job *job_for_pid(int pid) {
    for (int i = 0; i < MAX_JOBS; i++) {
        if (!jobs[i].used) continue;
        for (int k = 0; k < jobs[i].npids; k++) {
            if (jobs[i].pids[k] == pid) return &jobs[i];
        }
    }
    return NULL;
}

/* "%n" -> job n; nothing -> the most recent job */
static struct job *job_from_arg(const char *arg) {
    if (arg) {
        int n = atoi(arg[0] == '%' ? arg + 1 : arg);
        if (n >= 1 && n <= MAX_JOBS && jobs[n - 1].used) return &jobs[n - 1];
        return NULL;
    }
    for (int i = MAX_JOBS - 1; i >= 0; i--) {
        if (jobs[i].used) return &jobs[i];
    }
    return NULL;
}

static const char *name_of(struct job *j, int pid) {
    for (int k = 0; k < j->npids; k++) {
        if (j->pids[k] == pid) return j->names[k];
    }
    return "?";
}

static void report(const char *name, int status) {
    if (WIFSIGNALED(status)) {
        if (WTERMSIG(status) == SIGINT) {
            printf("\n");
        } else {
            printf("sh: %s killed by signal %d\n", name, WTERMSIG(status));
        }
    } else if (WEXITSTATUS(status) != 0 && WEXITSTATUS(status) != 127) {
        printf("sh: %s exited with code %d\n", name, WEXITSTATUS(status));
    }
}

/* Give the job the console and wait until it finishes or stops. */
static void wait_foreground(struct job *j) {
    tcsetpgrp(0, j->pgid);
    while (j->alive > 0) {
        int status;
        int pid = waitpid(-j->pgid, &status, WUNTRACED);
        if (pid < 0) break;
        if (WIFSTOPPED(status)) {
            j->stopped = 1;
            printf("\n[%d]+ Stopped  %s\n", job_number(j), j->cmd);
            break;
        }
        j->alive--;
        report(name_of(j, pid), status);
    }
    tcsetpgrp(0, shell_pgid);
    if (j->alive == 0) j->used = 0;
}

/* Collect background jobs that finished or stopped. */
static void reap_background(void) {
    int status, pid;
    while ((pid = waitpid(-1, &status, WNOHANG | WUNTRACED)) > 0) {
        struct job *j = job_for_pid(pid);
        if (!j) continue;
        if (WIFSTOPPED(status)) {
            j->stopped = 1;
            printf("[%d]+ Stopped  %s\n", job_number(j), j->cmd);
        } else if (--j->alive == 0) {
            printf("[%d]  Done     %s\n", job_number(j), j->cmd);
            j->used = 0;
        }
    }
}

/* fork + exec `argv` into process group `pgid` (0 = start a new one) with its
   stdin/stdout replaced by in_fd/out_fd. `extra_fd` (if >= 0) is closed in the
   child: the other end of a pipe. */
static int launch(char **argv, int in_fd, int out_fd, int extra_fd, int pgid) {
    char path[MAX_LINE];
    resolve(argv[0], path, sizeof(path));

    int pid = fork();
    if (pid == 0) {
        setpgid(0, pgid);
        /* The shell ignores terminal signals; the job must not */
        signal(SIGINT, SIG_DFL);
        signal(SIGTSTP, SIG_DFL);
        signal(SIGQUIT, SIG_DFL);
        if (in_fd != 0)  { dup2(in_fd, 0);  close(in_fd); }
        if (out_fd != 1) { dup2(out_fd, 1); close(out_fd); }
        if (extra_fd >= 0) close(extra_fd);
        execv(path, argv);
        printf("sh: %s: command not found\n", argv[0]);
        _exit(127);
    }
    if (pid < 0) {
        printf("sh: fork failed\n");
        return -1;
    }
    setpgid(pid, pgid ? pgid : pid); /* also in the parent: no race with exec */
    return pid;
}

static int builtin(char **argv, int argc) {
    if (strcmp(argv[0], "exit") == 0) {
        for (int i = 0; i < MAX_JOBS; i++) {
            if (jobs[i].used) kill(-jobs[i].pgid, SIGKILL);
        }
        exit(argc > 1 ? atoi(argv[1]) : 0);
    }
    if (strcmp(argv[0], "cd") == 0) {
        const char *dir = argc > 1 ? argv[1] : "/";
        if (chdir(dir) < 0) printf("cd: no such directory: %s\n", dir);
        return 1;
    }
    if (strcmp(argv[0], "pwd") == 0) {
        char cwd[MAX_LINE];
        if (getcwd(cwd, sizeof(cwd))) printf("%s\n", cwd);
        return 1;
    }
    if (strcmp(argv[0], "whoami") == 0) {
        printf("uid=%d gid=%d\n", getuid(), getgid());
        return 1;
    }
    if (strcmp(argv[0], "jobs") == 0) {
        for (int i = 0; i < MAX_JOBS; i++) {
            if (jobs[i].used) {
                printf("[%d]  %-8s %s\n", i + 1, jobs[i].stopped ? "Stopped" : "Running", jobs[i].cmd);
            }
        }
        return 1;
    }
    if (strcmp(argv[0], "fg") == 0 || strcmp(argv[0], "bg") == 0) {
        struct job *j = job_from_arg(argc > 1 ? argv[1] : NULL);
        if (!j) { printf("%s: no such job\n", argv[0]); return 1; }
        j->stopped = 0;
        if (argv[0][0] == 'f') {
            printf("%s\n", j->cmd);
            tcsetpgrp(0, j->pgid);
            kill(-j->pgid, SIGCONT);
            wait_foreground(j);
        } else {
            kill(-j->pgid, SIGCONT);
            printf("[%d] %s &\n", job_number(j), j->cmd);
        }
        return 1;
    }
    if (strcmp(argv[0], "kill") == 0) {
        int sig = SIGTERM;
        int i = 1;
        if (argc > 1 && argv[1][0] == '-') { sig = atoi(argv[1] + 1); i = 2; }
        if (i >= argc) { printf("usage: kill [-SIG] %%job|pid\n"); return 1; }
        int target;
        if (argv[i][0] == '%') {
            struct job *j = job_from_arg(argv[i]);
            if (!j) { printf("kill: no such job\n"); return 1; }
            target = -j->pgid;
            kill(target, sig);
            if (j->stopped) kill(target, SIGCONT); /* let it act on the signal */
        } else {
            target = atoi(argv[i]);
            if (kill(target, sig) < 0) printf("kill: (%d) no such process\n", target);
        }
        return 1;
    }
    if (strcmp(argv[0], "help") == 0) {
        printf("MYNEWOS user shell. Builtins: cd pwd whoami help exit jobs fg bg kill\n");
        printf("Programs: ls cat echo wc spin, plus any .elf on the disk\n");
        printf("Syntax: cmd args [> file] [&], cmd1 | cmd2. Ctrl-C interrupts, Ctrl-Z stops.\n");
        return 1;
    }
    return 0;
}

static void execute(char *line) {
    char cmdline[64];
    snprintf(cmdline, sizeof(cmdline), "%s", line);

    /* Background job? */
    int background = 0;
    char *amp = strrchr(line, '&');
    if (amp) { *amp = '\0'; background = 1; }

    /* Pipeline: split at the first '|' */
    char *rhs = strchr(line, '|');
    if (rhs) *rhs++ = '\0';

    /* Output redirection on the last command */
    char *outfile = NULL;
    char *gt = strchr(rhs ? rhs : line, '>');
    if (gt) {
        *gt++ = '\0';
        char *words[2];
        if (split(gt, words, 2) == 1) outfile = words[0];
    }

    char *argv1[MAX_ARGS], *argv2[MAX_ARGS];
    int argc1 = split(line, argv1, MAX_ARGS);
    int argc2 = rhs ? split(rhs, argv2, MAX_ARGS) : 0;
    if (argc1 == 0 || (rhs && argc2 == 0)) {
        if (rhs || gt) printf("sh: syntax error\n");
        return;
    }
    if (!rhs && !outfile && builtin(argv1, argc1)) return;

    struct job *j = NULL;
    for (int i = 0; i < MAX_JOBS; i++) {
        if (!jobs[i].used) { j = &jobs[i]; break; }
    }
    if (!j) { printf("sh: too many jobs\n"); return; }

    int out_fd = 1;
    if (outfile) {
        out_fd = open(outfile, O_WRONLY | O_CREAT | O_TRUNC);
        if (out_fd < 0) { printf("sh: cannot write %s\n", outfile); return; }
    }

    memset(j, 0, sizeof(*j));
    snprintf(j->cmd, sizeof(j->cmd), "%s", cmdline);
    if (rhs) {
        int fds[2];
        if (pipe(fds) < 0) { printf("sh: pipe failed\n"); return; }
        j->pids[0] = launch(argv1, 0, fds[1], fds[0], 0);
        j->pgid = j->pids[0];
        j->pids[1] = launch(argv2, fds[0], out_fd, fds[1], j->pgid);
        close(fds[0]);
        close(fds[1]);
    } else {
        j->pids[0] = launch(argv1, 0, out_fd, -1, 0);
        j->pgid = j->pids[0];
    }
    if (out_fd != 1) close(out_fd);

    snprintf(j->names[0], sizeof(j->names[0]), "%s", argv1[0]);
    if (rhs) snprintf(j->names[1], sizeof(j->names[1]), "%s", argv2[0]);
    j->npids = rhs ? 2 : 1;
    for (int k = 0; k < j->npids; k++) {
        if (j->pids[k] > 0) j->alive++;
    }
    if (j->alive == 0) return;
    j->used = 1;

    if (background) {
        printf("[%d] %d\n", job_number(j), j->pgid);
    } else {
        wait_foreground(j);
    }
}

int main(void) {
    char line[MAX_LINE];

    /* The shell leads its own process group and owns the console; terminal
       signals are for the jobs it runs, not for the shell itself */
    signal(SIGINT, SIG_IGN);
    signal(SIGTSTP, SIG_IGN);
    signal(SIGQUIT, SIG_IGN);
    setpgid(0, 0);
    shell_pgid = getpid();
    tcsetpgrp(0, shell_pgid);

    printf("MYNEWOS user shell. Type 'help' for help, 'exit' to return to the kernel console.\n");

    for (;;) {
        reap_background();

        char cwd[MAX_LINE];
        printf("%s$ ", getcwd(cwd, sizeof(cwd)) ? cwd : "?");

        long n = read(0, line, sizeof(line) - 1);
        if (n == 0) break; /* end of input */
        if (n < 0) continue; /* interrupted */
        line[n] = '\0';
        if (line[n - 1] == '\n') line[n - 1] = '\0';
        execute(line);
    }
    return 0;
}
