/*
 * sh — the MYNEWOS user shell (runs in Ring 3).
 *
 *   cmd args...        run /cmd.elf (or a path) and wait for it
 *   cmd args... &      run it in the background
 *   cmd ... > file     redirect standard output to a file
 *   cmd1 ... | cmd2    connect two commands with a pipe
 *
 * Builtins: cd, pwd, whoami, help, exit.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/wait.h>

#define MAX_LINE 256
#define MAX_ARGS 16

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

/* fork + exec `argv` with its stdin/stdout replaced by in_fd/out_fd.
   `extra_fd` (if >= 0) is closed in the child: the other end of a pipe. */
static int launch(char **argv, int in_fd, int out_fd, int extra_fd) {
    char path[MAX_LINE];
    resolve(argv[0], path, sizeof(path));

    int pid = fork();
    if (pid == 0) {
        if (in_fd != 0)  { dup2(in_fd, 0);  close(in_fd); }
        if (out_fd != 1) { dup2(out_fd, 1); close(out_fd); }
        if (extra_fd >= 0) close(extra_fd);
        execv(path, argv);
        printf("sh: %s: command not found\n", argv[0]);
        _exit(127);
    }
    if (pid < 0) {
        printf("sh: fork failed\n");
    }
    return pid;
}

static void report(const char *name, int status) {
    if (WIFSIGNALED(status)) {
        printf("sh: %s killed by signal %d\n", name, WTERMSIG(status));
    } else if (WEXITSTATUS(status) != 0 && WEXITSTATUS(status) != 127) {
        printf("sh: %s exited with code %d\n", name, WEXITSTATUS(status));
    }
}

static int builtin(char **argv, int argc) {
    if (strcmp(argv[0], "exit") == 0) {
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
    if (strcmp(argv[0], "help") == 0) {
        printf("MYNEWOS user shell. Builtins: cd pwd whoami help exit\n");
        printf("Programs: ls cat echo, plus any .elf on the disk\n");
        printf("Syntax: cmd args [> file] [&], cmd1 | cmd2\n");
        return 1;
    }
    return 0;
}

static void execute(char *line) {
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

    int out_fd = 1;
    if (outfile) {
        out_fd = open(outfile, O_WRONLY | O_CREAT | O_TRUNC);
        if (out_fd < 0) { printf("sh: cannot write %s\n", outfile); return; }
    }

    int pids[2] = { -1, -1 };
    if (rhs) {
        int fds[2];
        if (pipe(fds) < 0) { printf("sh: pipe failed\n"); return; }
        pids[0] = launch(argv1, 0, fds[1], fds[0]);
        pids[1] = launch(argv2, fds[0], out_fd, fds[1]);
        close(fds[0]);
        close(fds[1]);
    } else {
        pids[0] = launch(argv1, 0, out_fd, -1);
    }
    if (out_fd != 1) close(out_fd);

    if (background) {
        printf("[%d]\n", rhs ? pids[1] : pids[0]);
        return;
    }
    for (int i = 0; i < 2; i++) {
        if (pids[i] > 0) {
            int status;
            if (waitpid(pids[i], &status, 0) == pids[i]) {
                report(i == 0 ? argv1[0] : argv2[0], status);
            }
        }
    }
}

int main(void) {
    char line[MAX_LINE];
    printf("MYNEWOS user shell. Type 'help' for help, 'exit' to return to the kernel console.\n");

    for (;;) {
        /* Collect finished background jobs */
        int status;
        int pid;
        while ((pid = waitpid(-1, &status, WNOHANG)) > 0) {
            printf("[%d] done\n", pid);
        }

        char cwd[MAX_LINE];
        printf("%s$ ", getcwd(cwd, sizeof(cwd)) ? cwd : "?");

        long n = read(0, line, sizeof(line) - 1);
        if (n <= 0) break; /* end of input */
        line[n] = '\0';
        if (line[n - 1] == '\n') line[n - 1] = '\0';
        execute(line);
    }
    return 0;
}
