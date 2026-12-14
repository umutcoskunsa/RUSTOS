# Context switch entry stubs.
#
# timer_interrupt_handler_asm (vector 32) calls process_schedule, which also
# counts the tick and sends the APIC EOI. yield_handler_asm (vector 0x81, used by
# kernel code via `int 0x81`) calls process_yield, which only reschedules.
#
# Both build an InterruptFrame (see process/mod.rs) on the current stack, pass
# its address to Rust, and resume whichever frame's address Rust returns.

.macro SAVE_CONTEXT
    # 1. Hardware has already pushed: SS, RSP, RFLAGS, CS, RIP
    # We push a "dummy" 0 error code to make the frame look like an exception frame (6 values)
    push 0
    # Push a sentinel to verify alignment and offset in Rust (32-bit immediate)
    push 0x12345678

    # 2. Push all general purpose registers
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
.endm

.macro RESTORE_CONTEXT
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax

    # Clean up sentinel, dummy error code and return
    add rsp, 16
    iretq
.endm

# Before resuming a Ring 3 context, signal_return_hook (signal.rs) may rewrite
# the frame to enter a signal handler. The frame is 16-byte aligned there.
#
# Frame is 6 values (48 bytes) + 15 GPRs (120 bytes) = 168 bytes.
# [rsp + 136] = RIP, [rsp + 144] = CS (after r15..rax, sentinel, error code):
# if CS.RPL is 3 we came from Ring 3 and
# must swap GS on entry and before returning there.

.global timer_interrupt_handler_asm
timer_interrupt_handler_asm:
    SAVE_CONTEXT
    test qword ptr [rsp + 144], 3
    jz .Ltimer_skip_swap_entry
    swapgs
.Ltimer_skip_swap_entry:
    mov rdi, rsp
    call process_schedule
    # RAX holds the RSP of the frame to resume
    mov rsp, rax
    test qword ptr [rsp + 144], 3
    jz .Ltimer_skip_swap_exit
    mov rdi, rsp
    call signal_return_hook
    swapgs
.Ltimer_skip_swap_exit:
    RESTORE_CONTEXT

.global yield_handler_asm
yield_handler_asm:
    SAVE_CONTEXT
    test qword ptr [rsp + 144], 3
    jz .Lyield_skip_swap_entry
    swapgs
.Lyield_skip_swap_entry:
    mov rdi, rsp
    call process_yield
    mov rsp, rax
    test qword ptr [rsp + 144], 3
    jz .Lyield_skip_swap_exit
    mov rdi, rsp
    call signal_return_hook
    swapgs
.Lyield_skip_swap_exit:
    RESTORE_CONTEXT

# return_to_user(frame: *const InterruptFrame) -> !
# Resume a Ring 3 context from a complete register frame (used by
# rt_sigreturn, which must restore rcx/r11 too, so it cannot use sysret).
.global return_to_user
return_to_user:
    mov rsp, rdi
    swapgs
    RESTORE_CONTEXT
