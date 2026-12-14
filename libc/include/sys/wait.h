#ifndef _SYS_WAIT_H
#define _SYS_WAIT_H

/* Wait status encoding (same as Linux) */
#define WNOHANG 1

#define WIFEXITED(s)   (((s) & 0x7f) == 0)
#define WEXITSTATUS(s) (((s) >> 8) & 0xff)
#define WIFSIGNALED(s) (((s) & 0x7f) != 0)
#define WTERMSIG(s)    ((s) & 0x7f)

int waitpid(int pid, int *status, int options);
int wait(int *status);

#endif /* _SYS_WAIT_H */
