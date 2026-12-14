; =============================================================================
; crt0.S — C Runtime entry point for MYNEWOS
;
; This is the first code that runs in a C program. The kernel starts it with
; the SysV initial stack: [rsp] = argc, [rsp+8..] = argv pointers, NULL, envp.
; =============================================================================

section .text
global _start
extern main
extern exit

_start:
    ; 1. Call main(argc, argv)
    mov rdi, [rsp]      ; argc
    lea rsi, [rsp + 8]  ; argv
    and rsp, -16        ; ABI: 16-byte aligned stack at the call
    call main

    ; 2. Call exit with the return value of main
    mov rdi, rax
    call exit

    ; 3. Safety catch
    ud2

section .note.GNU-stack noalloc noexec nowrite progbits
