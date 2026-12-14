#ifndef _SIGNAL_H
#define _SIGNAL_H

/* Signal numbers (same as Linux x86_64) */
#define SIGHUP   1
#define SIGINT   2
#define SIGQUIT  3
#define SIGILL   4
#define SIGABRT  6
#define SIGKILL  9
#define SIGUSR1  10
#define SIGSEGV  11
#define SIGUSR2  12
#define SIGPIPE  13
#define SIGALRM  14
#define SIGTERM  15
#define SIGCHLD  17
#define SIGCONT  18
#define SIGSTOP  19
#define SIGTSTP  20
#define SIGTTIN  21
#define SIGTTOU  22
#define NSIG     32

typedef void (*sighandler_t)(int);
typedef int sig_atomic_t;

#define SIG_DFL ((sighandler_t)0)
#define SIG_IGN ((sighandler_t)1)
#define SIG_ERR ((sighandler_t)-1)

/* Install a handler; returns the previous one (or SIG_ERR). Handlers stay
   installed after they run; the signal is blocked while its handler runs. */
sighandler_t signal(int sig, sighandler_t handler);
/* pid > 0: that process; pid < 0: process group -pid; pid == 0: own group */
int kill(int pid, int sig);
int raise(int sig);

#endif /* _SIGNAL_H */
