/* crash — dereferences NULL. The kernel must kill only this process
   (the shell reports "killed by signal 11") and keep running. */
#include <stdio.h>

int main(void) {
    printf("crash: writing to address 0...\n");
    volatile int *p = (volatile int *)0;
    *p = 1;
    printf("crash: still alive?!\n");
    return 0;
}
