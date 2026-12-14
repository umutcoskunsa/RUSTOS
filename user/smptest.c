/* smptest — CPU-bound workers run in parallel on every CPU while checking
   that their FPU/SSE state survives context switches. Prints
   "SMPTEST: PASS" when the workers ran on at least two CPUs without errors. */
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/wait.h>

#define WORKERS 4
#define MXCSR_DEFAULT 0x1F80

struct result {
    unsigned cpu_mask;
    int fpu_errors;
    long rounds;
};

static unsigned read_mxcsr(void) {
    unsigned v;
    __asm__ volatile("stmxcsr %0" : "=m"(v));
    return v;
}

static void write_mxcsr(unsigned v) {
    __asm__ volatile("ldmxcsr %0" : : "m"(v));
}

/* xmm15 is never used by the compiler's code here, so a value parked in it
   only survives if the kernel saves and restores SSE registers */
static void write_xmm15(unsigned long v) {
    __asm__ volatile("movq %0, %%xmm15" : : "r"(v) : "xmm15");
}

static unsigned long read_xmm15(void) {
    unsigned long v;
    __asm__ volatile("movq %%xmm15, %0" : "=r"(v));
    return v;
}

static void worker(int id, int out_fd) {
    struct result r = { 0, 0, 0 };
    /* Every worker uses its own SSE rounding mode (MXCSR.RC = id) and keeps its
       own tag in xmm15: if FPU/SSE state leaked between processes sharing a
       CPU, a worker would see another one's values */
    unsigned mode = MXCSR_DEFAULT | ((unsigned)id << 13);
    unsigned long tag = 0x5EED0000UL + (unsigned long)id;
    write_mxcsr(mode);
    write_xmm15(tag);

    double seed = getpid();
    long start = getticks();
    while (getticks() - start < 800) {
        double sum = 0;
        for (int i = 1; i <= 2000; i++) sum += (seed + i) * 0.5;
        double expect = 0.5 * (2000 * seed + 2001000.0); /* exact in double */
        if (sum != expect) r.fpu_errors++;
        if ((read_mxcsr() & 0xFFC0) != (mode & 0xFFC0)) r.fpu_errors++;
        if (read_xmm15() != tag) r.fpu_errors++;

        unsigned cpu = 0;
        getcpu(&cpu, NULL);
        r.cpu_mask |= 1u << cpu;
        r.rounds++;
    }
    write(out_fd, &r, sizeof(r));
    exit(0);
}

int main(void) {
    int fds[2];
    pipe(fds);
    for (int w = 0; w < WORKERS; w++) {
        if (fork() == 0) {
            close(fds[0]);
            worker(w, fds[1]);
        }
    }
    close(fds[1]);

    unsigned mask = 0;
    int errors = 0;
    long rounds = 0;
    for (int w = 0; w < WORKERS; w++) {
        struct result r;
        if (read(fds[0], &r, sizeof(r)) != sizeof(r)) { errors++; continue; }
        printf("SMPTEST: worker cpus=%#x rounds=%ld fpu_errors=%d\n", r.cpu_mask, r.rounds, r.fpu_errors);
        mask |= r.cpu_mask;
        errors += r.fpu_errors;
        rounds += r.rounds;
    }
    for (int w = 0; w < WORKERS; w++) wait(NULL);

    int cpus = 0;
    for (unsigned m = mask; m; m >>= 1) cpus += m & 1;
    printf("SMPTEST: workers=%d cpus=%d rounds=%ld fpu_errors=%d\n", WORKERS, cpus, rounds, errors);
    if (cpus >= 2 && errors == 0) {
        printf("SMPTEST: PASS\n");
        return 0;
    }
    printf("SMPTEST: FAIL\n");
    return 1;
}
