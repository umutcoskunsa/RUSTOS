/* spin — burn CPU forever without making syscalls (stop it with Ctrl-C).
   Signals can only reach it through the timer interrupt path. */
#include <stdio.h>

int main(void) {
    printf("spin: running (Ctrl-C to stop, Ctrl-Z to suspend)\n");
    volatile unsigned long counter = 0;
    for (;;) counter++;
}
