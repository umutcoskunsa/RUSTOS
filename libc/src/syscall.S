; =============================================================================
; syscall.S — Raw system call wrappers for MYNEWOS x86_64 user-space
;
; Calling convention (x86_64 System V):
;   Arguments:  rdi, rsi, rdx, r10, r8, r9
;   Syscall #:  rax
;   Return:     rax
;
; The kernel preserves every register except rax, rcx and r11, and returns -1
; on error. Syscall numbers follow Linux where one exists:
;   0  = read    1  = write   2  = open    3  = close   8  = lseek
;   9  = mmap    12 = brk     22 = pipe    24 = sched_yield
;   33 = dup2    39 = getpid  57 = fork    59 = execve  60 = exit
;   61 = wait4   62 = kill    79 = getcwd  80 = chdir   82 = rename
;   87 = unlink  102 = getuid 104 = getgid 105 = setuid 106 = setgid
;   110 = getppid
; Custom: 40 = getkey, 41 = screen_blit, 42 = getticks, 400 = spawn,
;         401 = listdir
; =============================================================================

section .text

; long syscall0(long n)
global syscall0
syscall0:
    mov rax, rdi
    syscall
    ret

; long syscall1(long n, long a1)
global syscall1
syscall1:
    mov rax, rdi
    mov rdi, rsi
    syscall
    ret

; long syscall2(long n, long a1, long a2)
global syscall2
syscall2:
    mov rax, rdi
    mov rdi, rsi
    mov rsi, rdx
    syscall
    ret

; long syscall3(long n, long a1, long a2, long a3)
global syscall3
syscall3:
    mov rax, rdi
    mov rdi, rsi
    mov rsi, rdx
    mov rdx, rcx
    syscall
    ret

; long syscall6(long n, long a1, long a2, long a3, long a4, long a5, long a6)
global syscall6
syscall6:
    ; On x86_64 SysV: n=rdi, a1=rsi, a2=rdx, a3=rcx, a4=r8, a5=r9, a6=stack
    ; For 6-arg syscall: rax=n, rdi=a1, rsi=a2, rdx=a3, r10=a4, r8=a5, r9=a6
    mov rax, rdi
    mov rdi, rsi
    mov rsi, rdx
    mov rdx, rcx
    mov r10, r8
    mov r8,  r9
    syscall
    ret

; Wrappers whose C arguments already sit in rdi, rsi, rdx
%macro SIMPLE_SYSCALL 2
global %1
%1:
    mov rax, %2
    syscall
    ret
%endmacro

; =============================================================================
; Standard POSIX wrappers
; =============================================================================

SIMPLE_SYSCALL write, 1           ; ssize_t write(int fd, const void *buf, size_t count)
SIMPLE_SYSCALL read, 0            ; ssize_t read(int fd, void *buf, size_t count)
SIMPLE_SYSCALL brk, 12            ; void *brk(long addr) — returns the new break
SIMPLE_SYSCALL getpid, 39         ; int getpid(void)
SIMPLE_SYSCALL getppid, 110       ; int getppid(void)
SIMPLE_SYSCALL close, 3           ; int close(int fd)
SIMPLE_SYSCALL lseek, 8           ; long lseek(int fd, long offset, int whence)
SIMPLE_SYSCALL fork, 57           ; int fork(void)
SIMPLE_SYSCALL execve, 59         ; int execve(const char *path, char *const argv[], char *const envp[])
SIMPLE_SYSCALL waitpid, 61        ; int waitpid(int pid, int *status, int options)
SIMPLE_SYSCALL pipe, 22           ; int pipe(int fds[2])
SIMPLE_SYSCALL dup2, 33           ; int dup2(int oldfd, int newfd)
SIMPLE_SYSCALL chdir, 80          ; int chdir(const char *path)
SIMPLE_SYSCALL getuid, 102        ; int getuid(void)
SIMPLE_SYSCALL getgid, 104        ; int getgid(void)
SIMPLE_SYSCALL setuid, 105        ; int setuid(int uid)
SIMPLE_SYSCALL setgid, 106        ; int setgid(int gid)
SIMPLE_SYSCALL sched_yield, 24    ; int sched_yield(void)
SIMPLE_SYSCALL kill, 62           ; int kill(int pid, int sig)
SIMPLE_SYSCALL setpgid, 109       ; int setpgid(int pid, int pgid)
SIMPLE_SYSCALL getpgid, 121       ; int getpgid(int pid)
SIMPLE_SYSCALL __sigaction, 13    ; long __sigaction(int sig, handler, restorer)
SIMPLE_SYSCALL getcpu, 309        ; int getcpu(unsigned *cpu, unsigned *node)

; Sockets (custom numbers, see kernel syscall/mod.rs)
SIMPLE_SYSCALL socket, 410        ; int socket(int domain, int type, int protocol)
SIMPLE_SYSCALL connect, 411       ; int connect(int fd, const struct sockaddr *, socklen_t)
SIMPLE_SYSCALL bind, 412          ; int bind(int fd, const struct sockaddr *, socklen_t)
SIMPLE_SYSCALL listen, 413        ; int listen(int fd, int backlog)
SIMPLE_SYSCALL accept, 414        ; int accept(int fd, struct sockaddr *, socklen_t *)

; void __restore_rt(void) — signal handlers return here; restores the
; interrupted context. Never returns.
global __restore_rt
__restore_rt:
    mov rax, 15
    syscall
    ud2

; int tcsetpgrp(int fd, int pgid) — make pgid the console's foreground group
global tcsetpgrp
tcsetpgrp:
    mov rdi, rsi
    mov rax, 403
    syscall
    ret

; int tcgetpgrp(int fd)
global tcgetpgrp
tcgetpgrp:
    mov rax, 404
    syscall
    ret

; int execv(const char *path, char *const argv[])
global execv
execv:
    xor edx, edx                  ; envp = NULL
    mov rax, 59
    syscall
    ret

; int wait(int *status) — waitpid(-1, status, 0)
global $wait            ; "$" escapes the WAIT mnemonic
$wait:
    mov rsi, rdi
    mov rdi, -1
    xor edx, edx
    mov rax, 61
    syscall
    ret

; char *getcwd(char *buf, size_t size) — returns buf, or NULL on error
global getcwd
getcwd:
    push rdi
    mov rax, 79
    syscall
    pop rdi
    test rax, rax
    js .fail
    mov rax, rdi
    ret
.fail:
    xor eax, eax
    ret

; void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off)
; C args: addr=rdi, len=rsi, prot=rdx, flags=rcx, fd=r8, off=r9
; Syscall args are the same except the 4th goes in r10 (rcx is used by SYSCALL)
global mmap
mmap:
    mov r10, rcx
    mov rax, 9
    syscall
    ret

SIMPLE_SYSCALL munmap, 11         ; int munmap(void *addr, size_t len)
SIMPLE_SYSCALL frames_used, 402   ; long frames_used(void) — physical frames in use

; void _exit(int status) — raw exit without atexit handlers
global _exit
_exit:
    mov rax, 60
    syscall
    ud2              ; should not reach here

; Helper: rsi = strlen(rdi). Clobbers rax, rcx; preserves rdi.
%macro STRLEN_RDI_TO_RSI 0
    push rdi
    xor al, al
    mov rcx, -1
    repne scasb
    not rcx
    dec rcx
    mov rsi, rcx
    pop rdi
%endmacro

; int open(const char *name, int flags, ...)
; Kernel expects: rdi=name, rsi=len, rdx=flags
global open
open:
    mov rdx, rsi   ; flags
    STRLEN_RDI_TO_RSI
    mov rax, 2
    syscall
    ret

; int spawn(const char *path) — start a program; returns its PID
global spawn
spawn:
    STRLEN_RDI_TO_RSI
    mov rax, 400
    syscall
    ret

; long listdir(const char *path, char *buf, size_t len)
global listdir
listdir:
    mov rax, 401
    syscall
    ret

; int getkey(void)
global getkey
getkey:
    mov rax, 40
    syscall
    ret

; int screen_blit(const void *buf, int w, int h)
global screen_blit
screen_blit:
    mov rax, 41
    syscall
    ret

; long getticks(void)
global getticks
getticks:
    mov rax, 42
    syscall
    ret

; int unlink(const char *name)
global unlink
unlink:
    STRLEN_RDI_TO_RSI
    mov rax, 87
    syscall
    ret

; int rename(const char *oldname, const char *newname)
global rename
rename:
    mov rdx, rsi   ; new_name (NUL-terminated)
    STRLEN_RDI_TO_RSI
    mov rax, 82
    syscall
    ret

section .note.GNU-stack noalloc noexec nowrite progbits
