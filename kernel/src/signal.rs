/// POSIX-style signals.
///
/// Sending a signal marks it pending on the target (see `post`). Pending signals
/// are acted on when the process is about to return to user mode: at the end of
/// every syscall (`deliver_on_syscall_return`) and when the timer/yield stubs
/// resume a context that was interrupted in Ring 3 (`signal_return_hook`).
///
/// A caught signal runs its handler on the user stack. The handler returns into
/// the libc restorer, which calls rt_sigreturn; that restores every register
/// (via iretq, since sysret would clobber rcx/r11) and the signal mask.
use x86_64::instructions::interrupts::without_interrupts;
use crate::fs::Creds;
use crate::process::{self, InterruptFrame, ProcessState, SyscallFrame, PROCESS_TABLE};

pub const SIGINT:  u8 = 2;
pub const SIGKILL: u8 = 9;
pub const SIGSEGV: u8 = 11;
pub const SIGPIPE: u8 = 13;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;
pub const SIGTTOU: u8 = 22;
pub const NSIG: u8 = 32;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

fn bit(sig: u8) -> u64 { 1u64 << sig }

/// Signals that cannot be caught, ignored or blocked.
const UNBLOCKABLE: u64 = (1 << SIGKILL) | (1 << SIGSTOP);
const STOP_SIGNALS: u64 = (1 << SIGSTOP) | (1 << SIGTSTP) | (1 << SIGTTIN) | (1 << SIGTTOU);

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultAction { Terminate, Ignore, Stop }

fn default_action(sig: u8) -> DefaultAction {
    match sig {
        SIGCHLD | SIGCONT | 23 /* SIGURG */ | 28 /* SIGWINCH */ => DefaultAction::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DefaultAction::Stop,
        _ => DefaultAction::Terminate,
    }
}

/// Mark `sig` pending on process `idx` of the table (the caller holds the lock
/// and has checked permissions). Handles the immediate effects: SIGCONT resumes
/// a stopped process, stop signals cancel a pending SIGCONT, and the target is
/// woken from a blocking syscall so it can act on the signal.
pub fn post(table: &mut [process::Process], idx: usize, sig: u8) {
    let p = &mut table[idx];
    if matches!(p.state, ProcessState::Zombie(_)) || sig == 0 || sig >= NSIG {
        return;
    }
    if sig == SIGCONT {
        p.pending &= !STOP_SIGNALS;
        if let ProcessState::Stopped(_) = p.state {
            p.state = ProcessState::Ready;
            p.stop_reported = false;
        }
    }
    if STOP_SIGNALS & bit(sig) != 0 {
        p.pending &= !bit(SIGCONT);
    }
    if sig == SIGKILL {
        if let ProcessState::Stopped(_) = p.state {
            p.state = ProcessState::Ready; // let it run so it can die
        }
    }

    let handler = p.handlers[sig as usize];
    let ignored = sig != SIGKILL && sig != SIGSTOP
        && (handler == SIG_IGN || (handler == SIG_DFL && default_action(sig) == DefaultAction::Ignore));
    if ignored {
        return;
    }
    p.pending |= bit(sig);
    if p.state == ProcessState::Blocked && (bit(sig) & !p.blocked | bit(sig) & UNBLOCKABLE) != 0 {
        p.state = ProcessState::Ready; // interrupt the blocking syscall
    }
}

/// Send `sig` to process `pid`, or to process group `-pid` when pid < 0.
/// Only root or the owner may signal a process. sig 0 only checks.
pub fn send(pid: i64, sig: u8, sender: Creds) -> Result<(), &'static str> {
    if sig >= NSIG { return Err("Invalid signal"); }
    let me = process::current_pid();
    let result = without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        let targets: alloc::vec::Vec<usize> = table.iter().enumerate()
            .filter(|(_, p)| if pid > 0 { p.pid as i64 == pid } else { p.pgid as i64 == -pid })
            .filter(|(_, p)| !matches!(p.state, ProcessState::Zombie(_)))
            .map(|(i, _)| i)
            .collect();
        if targets.is_empty() {
            return Err("No such process");
        }
        let mut sent = false;
        for i in targets {
            if sender.uid != 0 && sender.uid != table[i].uid {
                continue;
            }
            post(&mut table, i, sig);
            sent = true;
        }
        if sent { Ok(()) } else { Err("Permission denied") }
    });
    // A process that signals itself acts on it before returning to user mode;
    // SIGKILL to self takes effect right away
    if result.is_ok() && sig == SIGKILL && me != 0 && pending_for(me) & bit(SIGKILL) != 0 {
        process::exit_current(SIGKILL as i64);
    }
    result
}

/// Whether `p` has a signal it would act on now.
pub fn deliverable(p: &process::Process) -> bool {
    p.pending & (!p.blocked | UNBLOCKABLE) != 0
}

fn pending_for(pid: usize) -> u64 {
    without_interrupts(|| {
        PROCESS_TABLE.lock().iter().find(|p| p.pid == pid).map_or(0, |p| p.pending & (!p.blocked | UNBLOCKABLE))
    })
}

/// Whether the calling process has a deliverable signal (blocking syscalls use
/// this to return early with EINTR).
pub fn interrupted() -> bool {
    let me = process::current_pid();
    me != 0 && pending_for(me) != 0
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

/// User register state at the point a signal interrupts the program.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UserRegs {
    pub rax: u64, pub rbx: u64, pub rcx: u64, pub rdx: u64,
    pub rsi: u64, pub rdi: u64, pub rbp: u64,
    pub r8: u64, pub r9: u64, pub r10: u64, pub r11: u64,
    pub r12: u64, pub r13: u64, pub r14: u64, pub r15: u64,
    pub rip: u64, pub rflags: u64, pub rsp: u64,
}

impl UserRegs {
    fn from_syscall(f: &SyscallFrame, result: u64) -> Self {
        UserRegs {
            rax: result, rbx: f.rbx, rcx: f.rcx, rdx: f.rdx, rsi: f.rsi, rdi: f.rdi, rbp: f.rbp,
            r8: f.r8, r9: f.r9, r10: f.r10, r11: f.r11,
            r12: f.r12, r13: f.r13, r14: f.r14, r15: f.r15,
            rip: f.rcx, rflags: f.r11, rsp: f.user_rsp,
        }
    }

    fn from_interrupt(f: &InterruptFrame) -> Self {
        UserRegs {
            rax: f.rax, rbx: f.rbx, rcx: f.rcx, rdx: f.rdx, rsi: f.rsi, rdi: f.rdi, rbp: f.rbp,
            r8: f.r8, r9: f.r9, r10: f.r10, r11: f.r11,
            r12: f.r12, r13: f.r13, r14: f.r14, r15: f.r15,
            rip: f.rip, rflags: f.rflags, rsp: f.rsp,
        }
    }

    fn write_interrupt(&self, f: &mut InterruptFrame) {
        f.rax = self.rax; f.rbx = self.rbx; f.rcx = self.rcx; f.rdx = self.rdx;
        f.rsi = self.rsi; f.rdi = self.rdi; f.rbp = self.rbp;
        f.r8 = self.r8; f.r9 = self.r9; f.r10 = self.r10; f.r11 = self.r11;
        f.r12 = self.r12; f.r13 = self.r13; f.r14 = self.r14; f.r15 = self.r15;
        f.rip = self.rip; f.rflags = self.rflags; f.rsp = self.rsp;
        f.cs = crate::gdt::get_user_code_selector().0 as u64;
        f.ss = crate::gdt::get_user_data_selector().0 as u64;
    }
}

/// Pushed on the user stack when a handler runs. `ret_addr` sits where a call
/// would leave its return address, so the handler's `ret` enters the restorer.
#[repr(C)]
struct SigFrame {
    ret_addr: u64,
    signo: u64,
    regs: UserRegs,
    old_blocked: u64,
    fpu: [u8; 512],
}

/// FXSAVE needs a 16-byte aligned area.
#[repr(C, align(16))]
struct FpuArea([u8; 512]);

enum Action {
    None,
    Terminate(u8),
    Stop(u8),
    Handler { sig: u8, handler: u64, restorer: u64, old_blocked: u64 },
}

/// Take the next deliverable signal of the calling process and decide what to do.
fn next_action() -> Action {
    let me = process::current_pid();
    without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        let Some(p) = table.iter_mut().find(|p| p.pid == me) else { return Action::None };
        if matches!(p.state, ProcessState::Zombie(_)) {
            return Action::None;
        }
        loop {
            let ready = p.pending & (!p.blocked | UNBLOCKABLE);
            if ready == 0 {
                return Action::None;
            }
            let sig = ready.trailing_zeros() as u8;
            p.pending &= !bit(sig);
            let handler = if bit(sig) & UNBLOCKABLE != 0 { SIG_DFL } else { p.handlers[sig as usize] };
            match handler {
                SIG_IGN => continue,
                SIG_DFL => match default_action(sig) {
                    DefaultAction::Ignore => continue,
                    DefaultAction::Terminate => return Action::Terminate(sig),
                    DefaultAction::Stop => return Action::Stop(sig),
                },
                handler => {
                    let old_blocked = p.blocked;
                    p.blocked |= bit(sig); // no nested delivery of the same signal
                    return Action::Handler { sig, handler, restorer: p.restorer, old_blocked };
                }
            }
        }
    })
}

/// Stop the calling process until SIGCONT (or SIGKILL) arrives.
fn stop_current(sig: u8) {
    let me = process::current_pid();
    without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        let Some(i) = table.iter().position(|p| p.pid == me) else { return };
        table[i].state = ProcessState::Stopped(sig);
        table[i].stop_reported = false;
        let ppid = table[i].ppid;
        if let Some(pi) = table.iter().position(|p| p.pid == ppid) {
            if table[pi].state == ProcessState::Blocked {
                table[pi].state = ProcessState::Ready; // parent may be in waitpid(WUNTRACED)
            }
            post(&mut table, pi, SIGCHLD);
        }
    });
    process::yield_now(); // returns once continued
}

/// Act on pending signals before returning to user mode with `regs`. Returns
/// true if `regs` was changed to enter a handler.
fn deliver(regs: &mut UserRegs) -> bool {
    loop {
        match next_action() {
            Action::None => return false,
            Action::Terminate(sig) => process::exit_current(sig as i64),
            Action::Stop(sig) => stop_current(sig),
            Action::Handler { sig, handler, restorer, old_blocked } => {
                // Skip the red zone and leave the frame so that rsp % 16 == 8 at
                // handler entry, as if the restorer had called it
                let size = core::mem::size_of::<SigFrame>() as u64;
                let sp = ((regs.rsp.wrapping_sub(128 + size)) & !0xF).wrapping_sub(8);
                if restorer == 0 || !process::prefault(sp, size, true) {
                    process::exit_current(SIGSEGV as i64);
                }
                let mut fpu = FpuArea([0; 512]);
                unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fpu.0.as_mut_ptr()); }
                let frame = SigFrame { ret_addr: restorer, signo: sig as u64, regs: *regs, old_blocked, fpu: fpu.0 };
                unsafe { core::ptr::write_unaligned(sp as *mut SigFrame, frame); }

                regs.rip = handler;
                regs.rsp = sp;
                regs.rdi = sig as u64;
                regs.rflags &= !(1 << 10); // DF clear on function entry
                return true;
            }
        }
    }
}

/// Called at the end of every syscall with its result.
pub fn deliver_on_syscall_return(frame: &mut SyscallFrame, result: u64) -> u64 {
    if process::current_pid() == 0 || pending_for(process::current_pid()) == 0 {
        return result;
    }
    let mut regs = UserRegs::from_syscall(frame, result);
    if !deliver(&mut regs) {
        return result;
    }
    // Enter the handler through the sysret path: rip/rflags/rsp live in the frame
    frame.rcx = regs.rip;
    frame.r11 = regs.rflags;
    frame.user_rsp = regs.rsp;
    frame.rdi = regs.rdi;
    regs.rax
}

/// Called by the timer/yield stubs right before resuming a Ring 3 context.
#[no_mangle]
pub extern "C" fn signal_return_hook(frame: *mut InterruptFrame) {
    let pid = process::current_pid();
    if pid == 0 || pending_for(pid) == 0 {
        return;
    }
    let frame = unsafe { &mut *frame };
    let mut regs = UserRegs::from_interrupt(frame);
    if deliver(&mut regs) {
        regs.write_interrupt(frame);
    }
}

unsafe extern "C" {
    /// context_switch.s: load `frame` as the stack and iretq through it to Ring 3.
    fn return_to_user(frame: *const InterruptFrame) -> !;
}

/// rt_sigreturn: restore the context saved when the handler was entered. The
/// handler's `ret` popped `ret_addr`, so the frame starts 8 bytes below rsp.
pub fn sigreturn(frame: &SyscallFrame) -> ! {
    let base = frame.user_rsp.wrapping_sub(8);
    let size = core::mem::size_of::<SigFrame>() as u64;
    if !process::prefault(base, size, false) {
        process::exit_current(SIGSEGV as i64);
    }
    let saved = unsafe { core::ptr::read_unaligned(base as *const SigFrame) };
    let mut regs = saved.regs;
    if !crate::vm::is_user_range(regs.rip, 1) {
        process::exit_current(SIGSEGV as i64);
    }
    // User code may only change the arithmetic flags and DF (not TF); IF stays on
    regs.rflags = (regs.rflags & 0xCD5) | 0x202;

    let me = process::current_pid();
    without_interrupts(|| {
        if let Some(p) = PROCESS_TABLE.lock().iter_mut().find(|p| p.pid == me) {
            p.blocked = saved.old_blocked & !UNBLOCKABLE;
        }
    });
    let fpu = FpuArea(saved.fpu);
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) fpu.0.as_ptr()); }

    // Signals unblocked by the restored mask may be delivered right away
    deliver(&mut regs);

    let mut iret = InterruptFrame { sentinel: 0x12345678, ..Default::default() };
    regs.write_interrupt(&mut iret);
    unsafe { return_to_user(&iret) }
}

/// rt_sigaction (simplified): install `handler` (SIG_DFL, SIG_IGN or an address)
/// for `sig`, with `restorer` as the return path. Returns the old handler.
pub fn sigaction(sig: u64, handler: u64, restorer: u64) -> Option<u64> {
    if sig == 0 || sig >= NSIG as u64 || bit(sig as u8) & UNBLOCKABLE != 0 {
        return None;
    }
    if handler > SIG_IGN && !crate::vm::is_user_range(handler, 1) {
        return None;
    }
    let me = process::current_pid();
    without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        let p = table.iter_mut().find(|p| p.pid == me)?;
        let old = core::mem::replace(&mut p.handlers[sig as usize], handler);
        if handler > SIG_IGN {
            p.restorer = restorer;
        }
        if handler == SIG_IGN {
            p.pending &= !bit(sig as u8);
        }
        Some(old)
    })
}
