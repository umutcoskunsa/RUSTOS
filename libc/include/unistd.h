#ifndef _UNISTD_H
#define _UNISTD_H

#include <stddef.h>

#define STDIN_FILENO  0
#define STDOUT_FILENO 1
#define STDERR_FILENO 2

/* Standard POSIX syscall wrappers */
int     close(int fd);
long    read(int fd, void *buf, size_t count);
long    write(int fd, const void *buf, size_t count);
long    lseek(int fd, long offset, int whence);
int     getpid(void);
int     getppid(void);
int     fork(void);
int     execve(const char *path, char *const argv[], char *const envp[]);
int     execv(const char *path, char *const argv[]);
int     pipe(int fds[2]);
int     dup2(int oldfd, int newfd);
int     chdir(const char *path);
char   *getcwd(char *buf, size_t size);
int     getuid(void);
int     getgid(void);
int     setuid(int uid);
int     setgid(int gid);
int     sched_yield(void);
int     setpgid(int pid, int pgid);
int     getpgid(int pid);
int     tcsetpgrp(int fd, int pgid);
int     tcgetpgrp(int fd);
/* CPU currently running the caller (node is always 0) */
int     getcpu(unsigned *cpu, unsigned *node);
void    _exit(int status) __attribute__((noreturn));

/* MYNEWOS specific */
int     getkey(void);
long    getticks(void);
int     screen_blit(const void *buf, int w, int h);
int     spawn(const char *path);
/* Write the entries of a directory (NULL or "" = cwd) to buf, one per line.
   Returns the number of bytes written, or -1. */
long    listdir(const char *path, char *buf, size_t len);
/* Number of physical memory frames (4 KiB) in use system-wide (for tests). */
long    frames_used(void);

#endif /* _UNISTD_H */
