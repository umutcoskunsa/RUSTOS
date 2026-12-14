/*
 * signal.c — signal handling for MYNEWOS libc
 */
#include <signal.h>
#include <unistd.h>

/* syscall.S: rt_sigaction(sig, handler, restorer) and the restorer that a
   handler returns into (it calls rt_sigreturn). */
extern long __sigaction(int sig, sighandler_t handler, void (*restorer)(void));
extern void __restore_rt(void);

sighandler_t signal(int sig, sighandler_t handler) {
    long old = __sigaction(sig, handler, __restore_rt);
    return old == -1 ? SIG_ERR : (sighandler_t)old;
}

int raise(int sig) {
    return kill(getpid(), sig);
}
