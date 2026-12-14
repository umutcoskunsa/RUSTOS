/// Syscall/SYSRET setup and dispatch.
/// Configures the IA32_STAR, IA32_LSTAR, and IA32_FMASK MSRs.
///
/// ABI (Linux-like): number in RAX, arguments in RDI, RSI, RDX, R10, R8, R9,
/// result in RAX. Every other register is preserved. Errors return -1 (u64::MAX).
use core::arch::asm;
use alloc::string::String;
use alloc::vec::Vec;
use x86_64::instructions::interrupts::without_interrupts;
use crate::ipc::FileDescriptor;
use crate::process::{self, SyscallFrame, PROCESS_TABLE};
use crate::vm;

// Syscall numbers (Linux-compatible subset)
pub const SYS_READ:        u64 = 0;
pub const SYS_WRITE:       u64 = 1;
pub const SYS_OPEN:        u64 = 2;   // (path_ptr, path_len, flags)
pub const SYS_CLOSE:       u64 = 3;
pub const SYS_LSEEK:       u64 = 8;
pub const SYS_MMAP:        u64 = 9;   // (addr, len, prot, flags, fd, offset)
pub const SYS_MUNMAP:      u64 = 11;
pub const SYS_SBRK:        u64 = 12;  // Linux brk
pub const SYS_RT_SIGACTION: u64 = 13; // simplified: (sig, handler, restorer) -> old handler
pub const SYS_RT_SIGRETURN: u64 = 15;
pub const SYS_PIPE:        u64 = 22;
pub const SYS_SCHED_YIELD: u64 = 24;
pub const SYS_DUP2:        u64 = 33;
pub const SYS_GETPID:      u64 = 39;
pub const SYS_GETKEY:      u64 = 40;  // Custom
pub const SYS_SCREEN_BLIT: u64 = 41;  // Custom
pub const SYS_GETTICKS:    u64 = 42;  // Custom
pub const SYS_FORK:        u64 = 57;
pub const SYS_EXECVE:      u64 = 59;  // (path, argv, envp) - NUL-terminated strings
pub const SYS_EXIT:        u64 = 60;
pub const SYS_WAIT4:       u64 = 61;  // (pid, *status, options)
pub const SYS_KILL:        u64 = 62;  // (pid, sig): pid < 0 = process group, 0 = own group
pub const SYS_GETCWD:      u64 = 79;  // (buf, size) -> length
pub const SYS_CHDIR:       u64 = 80;
pub const SYS_RENAME:      u64 = 82;
pub const SYS_UNLINK:      u64 = 87;
pub const SYS_GETUID:      u64 = 102;
pub const SYS_GETGID:      u64 = 104;
pub const SYS_SETUID:      u64 = 105;
pub const SYS_SETGID:      u64 = 106;
pub const SYS_SETPGID:     u64 = 109;
pub const SYS_GETPPID:     u64 = 110;
pub const SYS_GETPGID:     u64 = 121;
pub const SYS_GETCPU:      u64 = 309; // (*cpu, *node)
pub const SYS_SPAWN:       u64 = 400; // Custom: (path_ptr, path_len)
pub const SYS_LISTDIR:     u64 = 401; // Custom: (path, buf, len) -> '\n'-separated names
pub const SYS_FRAMES:      u64 = 402; // Custom: physical frames in use (for tests)
pub const SYS_TCSETPGRP:   u64 = 403; // Custom: (pgid) set the console's foreground group
pub const SYS_TCGETPGRP:   u64 = 404; // Custom: console foreground group
// Sockets use custom numbers: Linux's (41..50) collide with getkey/screen_blit/getticks
pub const SYS_SOCKET:      u64 = 410; // (domain, type, protocol): AF_INET + SOCK_STREAM only
pub const SYS_CONNECT:     u64 = 411; // (fd, sockaddr*, len)
pub const SYS_BIND:        u64 = 412; // (fd, sockaddr*, len)
pub const SYS_LISTEN:      u64 = 413; // (fd, backlog)
pub const SYS_ACCEPT:      u64 = 414; // (fd, sockaddr*, socklen*)

const ERR: u64 = u64::MAX;

// open() flags (Linux values)
const O_ACCMODE: u64 = 3;
const O_RDONLY:  u64 = 0;
const O_CREAT:   u64 = 0x40;
const O_TRUNC:   u64 = 0x200;
const O_APPEND:  u64 = 0x400;


/// Initialize the SYSCALL/SYSRET mechanism.
pub fn init() {
    unsafe {
        // IA32_EFER: Enable SCE (System Call Extensions) bit 0
        let efer: u64;
        asm!("rdmsr", in("ecx") 0xC0000080u32, out("eax") efer, out("edx") _);
        asm!("wrmsr", in("ecx") 0xC0000080u32, in("eax") efer | 1, in("edx") 0u32);

        // IA32_STAR (MSR 0xC0000081):
        // Bits 63:48 = SYSRET CS/SS (user CS = this + 16, user SS = this + 8)
        // Bits 47:32 = SYSCALL CS/SS (kernel CS = this, kernel SS = this + 8)
        //
        // GDT layout:
        //   0x00 = null
        //   0x08 = kernel code  (Ring 0)
        //   0x10 = kernel data  (Ring 0)
        //   0x18 = user data    (Ring 3)
        //   0x20 = user code    (Ring 3)
        //   0x28 = TSS
        //
        // SYSRET uses: SS = STAR[63:48]+8, CS = STAR[63:48]+16
        // To get SS=0x18 and CS=0x20, we MUST set STAR[63:48] to 0x10 (Kernel Data).
        let star_kernel: u64 = 0x0008; // Kernel: CS=0x08, SS=0x10
        let star_user:   u64 = 0x0010; // Result: SS=0x18, CS=0x20
        let star: u64 = (star_user << 48) | (star_kernel << 32);
        asm!("wrmsr", in("ecx") 0xC0000081u32, in("eax") star as u32, in("edx") (star >> 32) as u32);

        // IA32_LSTAR (MSR 0xC0000082): address of the syscall handler
        let handler = syscall_handler as u64;
        asm!("wrmsr", in("ecx") 0xC0000082u32, in("eax") handler as u32, in("edx") (handler >> 32) as u32);

        // IA32_FMASK (MSR 0xC0000084): mask applied to RFLAGS on syscall entry
        // Clear the Interrupt Flag (IF) so interrupts are disabled in the handler
        asm!("wrmsr", in("ecx") 0xC0000084u32, in("eax") 0x200u32, in("edx") 0u32);
    }

    crate::serial_println!("SYSCALL: SYSCALL/SYSRET mechanism initialized.");
}

/// Raw syscall entry point - naked function to preserve all registers exactly.
///
/// Builds a full SyscallFrame (process::SyscallFrame) on the process's kernel
/// stack. The user RSP is kept in the frame rather than only in the per-CPU
/// area, because a blocking syscall may yield and resume after other processes
/// have made syscalls on this CPU (or on a different CPU).
#[unsafe(naked)]
unsafe extern "C" fn syscall_handler() {
    core::arch::naked_asm!(
        // 1. Switch to Kernel Stack
        "swapgs",                         // Swap GS with KERNEL_GS_BASE (contains PerCpu ptr)
        "mov gs:[8], rsp",                // Stash user RSP in PerCpu.user_rsp (offset 8)
        "mov rsp, gs:[0]",                // Load kernel RSP from PerCpu.kernel_stack (offset 0)
        "and rsp, -16",                   // Ensure 16-byte alignment

        // 2. Save the complete user register state (16 qwords keeps 16-byte alignment)
        "push qword ptr gs:[8]",          // user RSP
        "push rcx",                       // user RIP (saved by hardware)
        "push r11",                       // user RFLAGS (saved by hardware)
        "push rbp", "push rbx",
        "push r12", "push r13", "push r14", "push r15",
        "push rdi", "push rsi", "push rdx",
        "push r10", "push r8", "push r9",
        "push rax",

        // 3. Dispatch to Rust: dispatch(rdi, rsi, rdx, number, frame)
        "mov rcx, rax",
        "mov r8, rsp",
        "call {dispatch}",

        // 4. Restore registers (the frame may have been rewritten by execve)
        "add rsp, 8",                     // skip saved RAX: RAX holds the return value
        "pop r9", "pop r8", "pop r10",
        "pop rdx", "pop rsi", "pop rdi",
        "pop r15", "pop r14", "pop r13", "pop r12",
        "pop rbx", "pop rbp",
        "pop r11",
        "pop rcx",

        // 5. Switch back to User Stack
        "pop qword ptr gs:[8]",
        "mov rsp, gs:[8]",
        "swapgs",                         // Restore user GS base
        "sysretq",
        dispatch = sym dispatch,
    );
}

/// Rust syscall dispatcher - called from the naked handler above.
extern "C" fn dispatch(arg1: u64, arg2: u64, arg3: u64, number: u64, frame: *mut SyscallFrame) -> u64 {
    let frame = unsafe { &mut *frame };
    let result = match number {
        SYS_READ        => sys_read(arg1, arg2, arg3),
        SYS_WRITE       => sys_write(arg1, arg2, arg3),
        SYS_OPEN        => sys_open(arg1, arg2, arg3),
        SYS_CLOSE       => sys_close(arg1),
        SYS_LSEEK       => sys_lseek(arg1, arg2, arg3),
        SYS_MMAP        => sys_mmap(arg1, arg2, frame.r10, frame.r8, frame.r9),
        SYS_MUNMAP      => sys_munmap(arg1, arg2),
        SYS_FRAMES      => crate::memory::frame_stats().0 as u64,
        SYS_SBRK        => sys_sbrk(arg1),
        SYS_PIPE        => sys_pipe(arg1),
        SYS_SCHED_YIELD => { process::yield_now(); 0 }
        SYS_DUP2        => sys_dup2(arg1, arg2),
        SYS_SPAWN       => sys_spawn(arg1, arg2),
        SYS_FORK        => process::fork_current(frame).map_or(ERR, |pid| pid as u64),
        SYS_EXECVE      => sys_execve(frame, arg1, arg2),
        // pid_t is a 32-bit int in C: sign-extend it (the upper half of the register is garbage)
        SYS_WAIT4       => sys_wait4(arg1 as i32 as i64, arg2, arg3),
        SYS_GETPID      => process::current_pid() as u64,
        SYS_GETPPID     => with_current(|p| p.ppid as u64).unwrap_or(ERR),
        SYS_GETUID      => with_current(|p| p.uid as u64).unwrap_or(ERR),
        SYS_GETGID      => with_current(|p| p.gid as u64).unwrap_or(ERR),
        SYS_SETUID      => sys_setid(arg1, true),
        SYS_SETGID      => sys_setid(arg1, false),
        SYS_GETCWD      => sys_getcwd(arg1, arg2),
        SYS_CHDIR       => sys_chdir(arg1),
        SYS_LISTDIR     => sys_listdir(arg1, arg2, arg3),
        SYS_GETKEY      => sys_getkey(),
        SYS_SCREEN_BLIT => sys_screen_blit(arg1, arg2 as u32, arg3 as u32),
        SYS_GETTICKS    => sys_getticks(),
        SYS_EXIT        => process::exit_current(process::exit_status(arg1 as u8)),
        SYS_KILL        => sys_kill(arg1 as i32 as i64, arg2),
        SYS_RT_SIGACTION => crate::signal::sigaction(arg1, arg2, arg3).unwrap_or(ERR),
        SYS_RT_SIGRETURN => crate::signal::sigreturn(frame),
        SYS_SETPGID     => sys_setpgid(arg1, arg2),
        SYS_GETPGID     => sys_getpgid(arg1),
        SYS_GETCPU      => sys_getcpu(arg1, arg2),
        SYS_TCSETPGRP   => { crate::console::set_foreground(arg1 as usize); 0 }
        SYS_TCGETPGRP   => crate::console::foreground() as u64,
        SYS_SOCKET      => sys_socket(arg1, arg2),
        SYS_CONNECT     => sys_connect(arg1, arg2, arg3),
        SYS_BIND        => sys_bind(arg1, arg2, arg3),
        SYS_LISTEN      => sys_listen(arg1, arg2),
        SYS_ACCEPT      => sys_accept(arg1, arg2, arg3),
        SYS_RENAME      => sys_rename(arg1, arg2, arg3),
        SYS_UNLINK      => sys_unlink(arg1, arg2),
        _               => ERR, // ENOSYS
    };
    // Pending signals are acted on before returning to user mode
    crate::signal::deliver_on_syscall_return(frame, result)
}

// =============================================================================
// Helpers: user memory and the current process
// =============================================================================

/// Borrow user memory. The pages are faulted in up front (lazy pages
/// allocated, copy-on-write broken for writes), so the kernel never page-faults
/// on them later while holding a lock. Invalid ranges return None (EFAULT).
fn user_bytes<'a>(ptr: u64, len: u64) -> Option<&'a [u8]> {
    if len == 0 { return Some(&[]); }
    if !process::prefault(ptr, len, false) { return None; }
    Some(unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) })
}

fn user_bytes_mut<'a>(ptr: u64, len: u64) -> Option<&'a mut [u8]> {
    if len == 0 { return Some(&mut []); }
    if !process::prefault(ptr, len, true) { return None; }
    Some(unsafe { core::slice::from_raw_parts_mut(ptr as *mut u8, len as usize) })
}

/// A (pointer, length) string argument.
fn user_str(ptr: u64, len: u64) -> Option<String> {
    let bytes = user_bytes(ptr, len)?;
    core::str::from_utf8(bytes).ok().map(String::from)
}

/// A NUL-terminated string argument (at most 4 KiB).
fn user_cstr(ptr: u64) -> Option<String> {
    let mut bytes = Vec::new();
    for i in 0..4096u64 {
        let b = *user_bytes(ptr.checked_add(i)?, 1)?.first()?;
        if b == 0 {
            return String::from_utf8(bytes).ok();
        }
        bytes.push(b);
    }
    None
}

fn with_current<R>(f: impl FnOnce(&mut process::Process) -> R) -> Option<R> {
    let me = process::current_pid();
    without_interrupts(|| PROCESS_TABLE.lock().iter_mut().find(|p| p.pid == me).map(f))
}

fn get_fd(fd: u64) -> Option<FileDescriptor> {
    with_current(|p| p.fd_table.get(fd as usize).cloned().flatten()).flatten()
}

/// Put `fd_obj` in the lowest free slot and return its number.
fn install_fd(fd_obj: FileDescriptor) -> u64 {
    with_current(|p| {
        if let Some(i) = p.fd_table.iter().position(|slot| slot.is_none()) {
            p.fd_table[i] = Some(fd_obj);
            i as u64
        } else {
            p.fd_table.push(Some(fd_obj));
            (p.fd_table.len() - 1) as u64
        }
    }).unwrap_or(ERR)
}

// =============================================================================
// Memory: brk and mmap
// =============================================================================

/// SYS_BRK: Linux brk(addr) sets the break to `addr` and returns the NEW break.
/// If addr is 0 or invalid, it returns the CURRENT break.
/// Pages are allocated on first touch, so growing only moves the break;
/// shrinking frees the pages above the new break.
fn sys_sbrk(addr: u64) -> u64 {
    let Some((old_break, cr3)) = with_current(|p| (p.heap_end, p.cr3)) else { return ERR };
    if addr <= vm::USER_HEAP_BASE || addr > vm::USER_MMAP_BASE {
        return old_break;
    }
    let new_break = (addr + 0xFFF) & !0xFFF;
    with_current(|p| p.heap_end = new_break);
    if new_break < old_break {
        vm::unmap_range(cr3, new_break, old_break);
        unsafe { core::arch::asm!("mov cr3, {}", in(reg) cr3); } // flush the TLB
    }
    new_break
}

/// SYS_MMAP: (addr hint (ignored), length, prot (ignored), flags, fd, offset).
/// Anonymous mappings are zero-filled on first touch. File mappings are private
/// copies: pages are read from the file on first touch and writes stay in memory.
fn sys_mmap(_addr: u64, length: u64, flags: u64, fd: u64, offset: u64) -> u64 {
    const MAP_ANONYMOUS: u64 = 0x20;
    if length == 0 { return ERR; }
    let len = (length + 0xFFF) & !0xFFF;

    let kind = if flags & MAP_ANONYMOUS != 0 {
        process::VmaKind::Anon
    } else {
        if offset % 4096 != 0 { return ERR; }
        let file = match get_fd(fd) {
            Some(FileDescriptor::ReadOnly(h)) => h.lock().file.clone(),
            // Open for writing: map a snapshot of the buffered contents
            Some(FileDescriptor::File(f)) => crate::fs::mem_file(f.lock().data.clone()),
            _ => return ERR,
        };
        process::VmaKind::File { file, offset }
    };

    with_current(|p| {
        let base = p.mmap_end;
        // Leave an unmapped guard page between regions
        if base + len + 4096 > vm::USER_END { return ERR; }
        p.mmap_end = base + len + 4096;
        p.vmas.push(process::Vma { start: base, end: base + len, kind });
        base
    }).unwrap_or(ERR)
}

/// SYS_MUNMAP: (addr, length)
fn sys_munmap(addr: u64, length: u64) -> u64 {
    if addr % 4096 != 0 || length == 0 || !vm::is_user_range(addr, length) { return ERR; }
    process::unmap_current(addr, addr + ((length + 0xFFF) & !0xFFF));
    0
}

// =============================================================================
// File descriptors
// =============================================================================

/// SYS_READ: Read up to `len` bytes into `buf` from `fd`. Blocks on empty
/// pipes and on the console until data (or end of file) is available.
fn sys_read(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let Some(buf) = user_bytes_mut(buf_ptr, len) else { return ERR };
    let Some(fd_obj) = get_fd(fd) else { return ERR };
    match fd_obj {
        FileDescriptor::StandardInput => crate::console::read_stdin(buf).map_or(ERR, |n| n as u64),
        FileDescriptor::PipeRead(end) => loop {
            let mut ready = |n: &mut usize| {
                let mut pipe = end.pipe.lock();
                if !pipe.buffer.is_empty() {
                    let count = core::cmp::min(buf.len(), pipe.buffer.len());
                    for (i, b) in pipe.buffer.drain(..count).enumerate() {
                        buf[i] = b;
                    }
                    *n = count;
                    true
                } else {
                    *n = 0;
                    pipe.writers == 0 // all write ends closed: end of file
                }
            };
            let mut n = 0;
            if ready(&mut n) {
                process::wake_blocked(); // writers may be waiting for space
                return n as u64;
            }
            if crate::signal::interrupted() {
                return ERR; // EINTR
            }
            // Block, then re-check so a write that raced with us is not missed
            process::block_current();
            if ready(&mut n) {
                process::unblock_current();
                process::wake_blocked();
                return n as u64;
            }
            process::yield_now();
        },
        FileDescriptor::File(file) => {
            let mut f = file.lock();
            if f.offset >= f.data.len() { return 0; } // EOF
            let n = core::cmp::min(buf.len(), f.data.len() - f.offset);
            buf[..n].copy_from_slice(&f.data[f.offset..f.offset + n]);
            f.offset += n;
            n as u64
        }
        FileDescriptor::ReadOnly(handle) => {
            let mut h = handle.lock();
            let n = h.file.read_at(h.offset, buf);
            h.offset += n as u64;
            n as u64
        }
        FileDescriptor::Socket(sock) => {
            let Some(id) = sock.connection() else { return ERR };
            block_until(|| match crate::net::tcp::recv(id, buf) {
                crate::net::tcp::IoResult::Done(n) => Some(n as u64),
                crate::net::tcp::IoResult::Closed => Some(0),
                crate::net::tcp::IoResult::Error => Some(ERR),
                crate::net::tcp::IoResult::WouldBlock => None,
            }).unwrap_or(ERR)
        }
        _ => ERR, // Can't read from write-only descriptors
    }
}

/// Run `attempt` until it produces a value, blocking in between. Returns None if
/// a signal interrupted the wait (EINTR). `attempt` runs again after the
/// process is marked Blocked so a wake-up that raced with the check is not lost.
fn block_until<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(v) = attempt() {
            return Some(v);
        }
        if crate::signal::interrupted() {
            return None;
        }
        process::block_current();
        if let Some(v) = attempt() {
            process::unblock_current();
            return Some(v);
        }
        process::yield_now();
    }
}

fn raise_sigpipe() {
    let me = process::current_pid();
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        if let Some(i) = table.iter().position(|p| p.pid == me) {
            crate::signal::post(&mut table, i, crate::signal::SIGPIPE);
        }
    });
}

/// SYS_WRITE: write `len` bytes from `buf` to `fd`. Blocks while a pipe is full.
fn sys_write(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let Some(bytes) = user_bytes(buf_ptr, len) else { return ERR };
    let Some(fd_obj) = get_fd(fd) else { return ERR };
    match fd_obj {
        FileDescriptor::StandardOutput | FileDescriptor::StandardError => {
            crate::print!("{}", String::from_utf8_lossy(bytes));
            len
        }
        FileDescriptor::PipeWrite(end) => {
            let mut written = 0;
            while written < bytes.len() {
                // Ok(n) = wrote n bytes, Err(true) = no readers left, Err(false) = full
                let try_write = |written: usize| -> Result<usize, bool> {
                    let mut pipe = end.pipe.lock();
                    if pipe.readers == 0 { return Err(true); }
                    let space = pipe.max_size - pipe.buffer.len();
                    if space == 0 { return Err(false); }
                    let n = core::cmp::min(space, bytes.len() - written);
                    pipe.buffer.extend(&bytes[written..written + n]);
                    Ok(n)
                };
                match try_write(written) {
                    Ok(n) => {
                        written += n;
                        process::wake_blocked(); // readers may be waiting for data
                    }
                    Err(true) => {
                        // EPIPE: nobody will ever read this
                        let me = process::current_pid();
                        x86_64::instructions::interrupts::without_interrupts(|| {
                            let mut table = PROCESS_TABLE.lock();
                            if let Some(i) = table.iter().position(|p| p.pid == me) {
                                crate::signal::post(&mut table, i, crate::signal::SIGPIPE);
                            }
                        });
                        return if written > 0 { written as u64 } else { ERR };
                    }
                    Err(false) if crate::signal::interrupted() => {
                        return if written > 0 { written as u64 } else { ERR }; // EINTR
                    }
                    Err(false) => {
                        process::block_current();
                        match try_write(written) {
                            Ok(n) => {
                                process::unblock_current();
                                written += n;
                                process::wake_blocked();
                            }
                            Err(true) => {
                                process::unblock_current();
                                return if written > 0 { written as u64 } else { ERR };
                            }
                            Err(false) => process::yield_now(),
                        }
                    }
                }
            }
            written as u64
        }
        FileDescriptor::Socket(sock) => {
            let Some(id) = sock.connection() else { return ERR };
            let mut written = 0;
            while written < bytes.len() {
                let step = block_until(|| match crate::net::tcp::send(id, &bytes[written..]) {
                    crate::net::tcp::IoResult::Done(n) => Some(Ok(n)),
                    crate::net::tcp::IoResult::WouldBlock => None,
                    _ => Some(Err(())),
                });
                match step {
                    Some(Ok(n)) => written += n,
                    Some(Err(())) => {
                        if written == 0 { raise_sigpipe(); }
                        break;
                    }
                    None => break, // EINTR
                }
            }
            if written > 0 { written as u64 } else { ERR }
        }
        FileDescriptor::File(file) => {
            let mut f = file.lock();
            let end = f.offset + bytes.len();
            if end > f.data.len() {
                f.data.resize(end, 0);
            }
            let off = f.offset;
            f.data[off..end].copy_from_slice(bytes);
            f.offset = end;
            f.dirty = true;
            len
        }
        _ => ERR, // Can't write to read-only descriptors
    }
}

/// SYS_OPEN: (path_ptr, path_len, flags). Read-only opens stream from disk;
/// writable opens buffer the file and write it back when the last reference
/// is closed.
fn sys_open(name_ptr: u64, name_len: u64, flags: u64) -> u64 {
    let Some(name) = user_str(name_ptr, name_len) else { return ERR };
    let path = crate::fs::absolute(&name);

    let fd_obj = if flags & O_ACCMODE == O_RDONLY && flags & (O_CREAT | O_TRUNC) == 0 {
        let Some(file) = crate::fs::open_read(&path) else { return ERR };
        FileDescriptor::ReadOnly(alloc::sync::Arc::new(spin::Mutex::new(
            crate::ipc::ReadHandle { file, offset: 0 },
        )))
    } else {
        if !crate::fs::can_write(&path) {
            return ERR; // EACCES
        }
        let existing = crate::fs::read_file(&path);
        if existing.is_none() && flags & O_CREAT == 0 {
            return ERR; // ENOENT
        }
        let created_or_truncated = existing.is_none() || flags & O_TRUNC != 0;
        let data = if flags & O_TRUNC != 0 { Vec::new() } else { existing.unwrap_or_default() };
        let (creds, _) = crate::fs::current_context();
        FileDescriptor::File(alloc::sync::Arc::new(spin::Mutex::new(crate::ipc::FileState {
            offset: if flags & O_APPEND != 0 { data.len() } else { 0 },
            data,
            name: path,
            creds,
            dirty: created_or_truncated,
        })))
    };
    install_fd(fd_obj)
}

/// SYS_CLOSE: Close a file descriptor. Closing the last reference to a file
/// opened for writing flushes it to disk.
fn sys_close(fd: u64) -> u64 {
    let taken = with_current(|p| p.fd_table.get_mut(fd as usize).and_then(|slot| slot.take())).flatten();
    match taken {
        Some(fd_obj) => {
            drop(fd_obj); // outside the table lock: may flush a file or wake pipe peers
            0
        }
        None => ERR,
    }
}

/// SYS_DUP2: make `new_fd` refer to the same open file as `old_fd`.
fn sys_dup2(old_fd: u64, new_fd: u64) -> u64 {
    if new_fd > 1024 { return ERR; }
    let Some(fd_obj) = get_fd(old_fd) else { return ERR };
    if old_fd == new_fd { return new_fd; }
    let replaced = with_current(|p| {
        if p.fd_table.len() <= new_fd as usize {
            p.fd_table.resize(new_fd as usize + 1, None);
        }
        p.fd_table[new_fd as usize].replace(fd_obj)
    });
    drop(replaced); // the previous occupant of new_fd is closed outside the lock
    new_fd
}

/// SYS_LSEEK: Change current file offset
/// arg1=fd, arg2=offset, arg3=whence (0=SET, 1=CUR, 2=END)
fn sys_lseek(fd: u64, offset: u64, whence: u64) -> u64 {
    let seek = |cur: u64, size: u64| -> Option<u64> {
        let base = match whence { 0 => 0, 1 => cur as i64, 2 => size as i64, _ => return None };
        let new = base.checked_add(offset as i64)?;
        if new < 0 { None } else { Some(new as u64) }
    };
    match get_fd(fd) {
        Some(FileDescriptor::File(file)) => {
            let mut f = file.lock();
            match seek(f.offset as u64, f.data.len() as u64) {
                Some(new) => { f.offset = new as usize; new }
                None => ERR,
            }
        }
        Some(FileDescriptor::ReadOnly(handle)) => {
            let mut h = handle.lock();
            let size = h.file.size();
            match seek(h.offset, size) {
                Some(new) => { h.offset = new; new }
                None => ERR,
            }
        }
        _ => ERR,
    }
}

// =============================================================================
// Sockets
// =============================================================================

fn get_socket(fd: u64) -> Option<alloc::sync::Arc<crate::net::socket::Socket>> {
    match get_fd(fd) {
        Some(FileDescriptor::Socket(s)) => Some(s),
        _ => None,
    }
}

/// SYS_SOCKET: only AF_INET (2) + SOCK_STREAM (1), i.e. TCP
fn sys_socket(domain: u64, kind: u64) -> u64 {
    if domain != 2 || kind & 0xF != 1 { return ERR; }
    install_fd(FileDescriptor::Socket(alloc::sync::Arc::new(crate::net::socket::Socket::new())))
}

/// SYS_BIND: choose the local port
fn sys_bind(fd: u64, addr_ptr: u64, len: u64) -> u64 {
    let Some(sock) = get_socket(fd) else { return ERR };
    let Some((_, port)) = user_bytes(addr_ptr, core::cmp::min(len, 16)).and_then(crate::net::socket::parse_sockaddr) else { return ERR };
    let mut state = sock.state.lock();
    match *state {
        crate::net::socket::SockState::Unbound { .. } => {
            *state = crate::net::socket::SockState::Unbound { port };
            0
        }
        _ => ERR,
    }
}

/// SYS_LISTEN: accept connections on the bound port
fn sys_listen(fd: u64, backlog: u64) -> u64 {
    let Some(sock) = get_socket(fd) else { return ERR };
    let mut state = sock.state.lock();
    match *state {
        crate::net::socket::SockState::Unbound { port } if port != 0 => {
            if !crate::net::tcp::listen(port, core::cmp::min(backlog, 64) as usize) { return ERR; } // EADDRINUSE
            *state = crate::net::socket::SockState::Listening(port);
            0
        }
        _ => ERR,
    }
}

/// SYS_ACCEPT: wait for a connection; returns a new socket fd and fills in the
/// peer address if addr is not NULL
fn sys_accept(fd: u64, addr_ptr: u64, len_ptr: u64) -> u64 {
    let Some(sock) = get_socket(fd) else { return ERR };
    let port = match *sock.state.lock() {
        crate::net::socket::SockState::Listening(port) => port,
        _ => return ERR,
    };
    let Some((id, ip, peer_port)) = block_until(|| crate::net::tcp::accept(port)) else { return ERR };
    let conn = crate::net::socket::Socket::new();
    *conn.state.lock() = crate::net::socket::SockState::Connected(id);
    let new_fd = install_fd(FileDescriptor::Socket(alloc::sync::Arc::new(conn)));
    if addr_ptr != 0 {
        let encoded = crate::net::socket::encode_sockaddr(ip, peer_port);
        if let Some(out) = user_bytes_mut(addr_ptr, 16) { out.copy_from_slice(&encoded); }
        if let Some(out) = user_bytes_mut(len_ptr, 4) { out.copy_from_slice(&16u32.to_le_bytes()); }
    }
    new_fd
}

/// SYS_CONNECT: open a connection; blocks until it is established or fails
fn sys_connect(fd: u64, addr_ptr: u64, len: u64) -> u64 {
    let Some(sock) = get_socket(fd) else { return ERR };
    let Some((ip, port)) = user_bytes(addr_ptr, core::cmp::min(len, 16)).and_then(crate::net::socket::parse_sockaddr) else { return ERR };
    let local_port = match *sock.state.lock() {
        crate::net::socket::SockState::Unbound { port } => port,
        _ => return ERR, // EISCONN
    };
    let id = crate::net::tcp::connect(ip, port, local_port);
    *sock.state.lock() = crate::net::socket::SockState::Connected(id);
    match block_until(|| crate::net::tcp::connect_status(id)) {
        Some(true) => 0,
        _ => ERR, // ECONNREFUSED / ETIMEDOUT / EINTR
    }
}

/// SYS_PIPE: Create a new pipe and write its two descriptors (read, write)
/// to the array of two u32s at `fds_ptr`.
fn sys_pipe(fds_ptr: u64) -> u64 {
    let Some(out) = user_bytes_mut(fds_ptr, 8) else { return ERR };
    let (read_end, write_end) = crate::ipc::create_pipe();
    let r = install_fd(read_end);
    let w = install_fd(write_end);
    if r == ERR || w == ERR { return ERR; }
    out[..4].copy_from_slice(&(r as u32).to_le_bytes());
    out[4..].copy_from_slice(&(w as u32).to_le_bytes());
    0
}

// =============================================================================
// Processes
// =============================================================================

/// SYS_SPAWN: Create a new process from an ELF file, inheriting file descriptors,
/// credentials and working directory. Returns the child PID.
fn sys_spawn(name_ptr: u64, name_len: u64) -> u64 {
    let Some(name) = user_str(name_ptr, name_len) else { return ERR };
    let Some(elf) = crate::fs::read_file(&name) else { return ERR };
    let ctx = process::SpawnContext::current();
    let argv = alloc::vec![name.clone()];
    match process::spawn(&elf, &name, &argv, ctx) {
        Ok(pid) => pid as u64,
        Err(e) => {
            crate::serial_println!("SYS_SPAWN: {}", e);
            ERR
        }
    }
}

/// SYS_EXECVE: (path, argv) with NUL-terminated strings; envp is ignored.
/// Does not return on success: the syscall returns into the new program.
fn sys_execve(frame: &mut SyscallFrame, path_ptr: u64, argv_ptr: u64) -> u64 {
    const MAX_ARGS: u64 = 64;
    let Some(path) = user_cstr(path_ptr) else { return ERR };

    let mut argv = Vec::new();
    if argv_ptr != 0 {
        for i in 0..MAX_ARGS {
            let Some(raw) = user_bytes(argv_ptr + i * 8, 8) else { return ERR };
            let p = u64::from_le_bytes(raw.try_into().unwrap());
            if p == 0 { break; }
            let Some(arg) = user_cstr(p) else { return ERR };
            argv.push(arg);
        }
    }
    if argv.is_empty() {
        argv.push(path.clone());
    }

    let Some(elf) = crate::fs::read_file(&path) else { return ERR };
    match process::exec_current(frame, &elf, &path, &argv) {
        Ok(()) => 0,
        Err(e) => {
            crate::serial_println!("SYS_EXECVE: {} ({})", e, path);
            ERR
        }
    }
}

/// SYS_WAIT4: (pid, *status, options). pid = -1 waits for any child.
/// Returns the reaped PID, 0 with WNOHANG if none exited yet, or -1 if there is
/// no such child.
fn sys_wait4(pid: i64, status_ptr: u64, options: u64) -> u64 {
    if status_ptr != 0 && user_bytes(status_ptr, 4).is_none() { return ERR; }
    let (child, status) = match process::wait(pid, options) {
        process::WaitResult::Reaped(child, status) => (child, status),
        process::WaitResult::Stopped(child, status) => (child, status),
        process::WaitResult::StillRunning => return 0,
        process::WaitResult::NoChildren => return ERR,  // ECHILD
        process::WaitResult::Interrupted => return ERR, // EINTR
    };
    if status_ptr != 0 {
        if let Some(out) = user_bytes_mut(status_ptr, 4) {
            out.copy_from_slice(&(status as i32).to_le_bytes());
        }
    }
    child as u64
}

/// SYS_KILL: (pid, sig). pid > 0: one process; pid < 0: process group -pid;
/// pid == 0: the caller's own group.
fn sys_kill(pid: i64, sig: u64) -> u64 {
    if sig >= crate::signal::NSIG as u64 { return ERR; }
    let target = if pid == 0 {
        match with_current(|p| p.pgid) { Some(g) => -(g as i64), None => return ERR }
    } else {
        pid
    };
    let (creds, _) = crate::fs::current_context();
    match crate::signal::send(target, sig as u8, creds) {
        Ok(_) => 0,
        Err(_) => ERR,
    }
}

/// SYS_SETPGID: (pid, pgid). pid 0 = caller; pgid 0 = use the target's PID.
/// Only the caller itself or one of its children may be moved.
fn sys_setpgid(pid: u64, pgid: u64) -> u64 {
    let me = process::current_pid();
    let target = if pid == 0 { me } else { pid as usize };
    let pgid = if pgid == 0 { target } else { pgid as usize };
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        match table.iter_mut().find(|p| p.pid == target && (p.pid == me || p.ppid == me)) {
            Some(p) => { p.pgid = pgid; 0 }
            None => ERR,
        }
    })
}

/// SYS_GETCPU: (*cpu, *node) - the CPU (LAPIC id) running the caller; node is 0
fn sys_getcpu(cpu_ptr: u64, node_ptr: u64) -> u64 {
    let cpu = crate::apic::local_id();
    for (ptr, value) in [(cpu_ptr, cpu), (node_ptr, 0)] {
        if ptr != 0 {
            match user_bytes_mut(ptr, 4) {
                Some(out) => out.copy_from_slice(&value.to_le_bytes()),
                None => return ERR,
            }
        }
    }
    0
}

/// SYS_GETPGID: (pid), 0 = caller
fn sys_getpgid(pid: u64) -> u64 {
    let target = if pid == 0 { process::current_pid() } else { pid as usize };
    x86_64::instructions::interrupts::without_interrupts(|| {
        PROCESS_TABLE.lock().iter().find(|p| p.pid == target).map_or(ERR, |p| p.pgid as u64)
    })
}

/// SYS_SETUID / SYS_SETGID: only root may change identity.
fn sys_setid(id: u64, is_uid: bool) -> u64 {
    if id > u16::MAX as u64 { return ERR; }
    with_current(|p| {
        if p.uid != 0 { return ERR; }
        if is_uid { p.uid = id as u16 } else { p.gid = id as u16 }
        0
    }).unwrap_or(ERR)
}

/// SYS_GETCWD: copy the working directory (NUL-terminated) into buf; returns its length.
fn sys_getcwd(buf_ptr: u64, size: u64) -> u64 {
    let Some(cwd) = with_current(|p| p.cwd.clone()) else { return ERR };
    let Some(buf) = user_bytes_mut(buf_ptr, size) else { return ERR };
    if buf.len() < cwd.len() + 1 { return ERR; }
    buf[..cwd.len()].copy_from_slice(cwd.as_bytes());
    buf[cwd.len()] = 0;
    cwd.len() as u64
}

/// SYS_CHDIR: change the working directory (NUL-terminated path).
fn sys_chdir(path_ptr: u64) -> u64 {
    let Some(path) = user_cstr(path_ptr) else { return ERR };
    let abs = crate::fs::absolute(&path);
    if !crate::fs::is_dir(&abs) { return ERR; }
    with_current(|p| p.cwd = abs).map_or(ERR, |_| 0)
}

/// SYS_LISTDIR: write the entries of a directory (NUL-terminated path; empty or
/// NULL = cwd) into buf, one name per line. Returns the number of bytes written
/// (the listing is truncated if buf is too small).
fn sys_listdir(path_ptr: u64, buf_ptr: u64, len: u64) -> u64 {
    let path = if path_ptr == 0 { String::new() } else {
        match user_cstr(path_ptr) { Some(p) => p, None => return ERR }
    };
    let path = if path.is_empty() { String::from(".") } else { path };
    let abs = crate::fs::absolute(&path);
    if !crate::fs::is_dir(&abs) { return ERR; }

    let Some(buf) = user_bytes_mut(buf_ptr, len) else { return ERR };
    let mut n = 0;
    for name in crate::fs::list_dir(&abs) {
        if n + name.len() + 1 > buf.len() { break; }
        buf[n..n + name.len()].copy_from_slice(name.as_bytes());
        buf[n + name.len()] = b'\n';
        n += name.len() + 1;
    }
    n as u64
}

// =============================================================================
// Devices
// =============================================================================

/// SYS_SCREEN_BLIT: Copy a 32-bit pixel buffer to the center of the screen.
/// arg1=buf_ptr, arg2=width, arg3=height
fn sys_screen_blit(buf_ptr: u64, w: u32, h: u32) -> u64 {
    if !crate::graphics::is_active() { return ERR; }
    let Some(bytes) = user_bytes(buf_ptr, w as u64 * h as u64 * 4) else { return ERR };
    if buf_ptr % 4 != 0 { return ERR; }
    let buffer = unsafe { core::slice::from_raw_parts(bytes.as_ptr() as *const u32, (w * h) as usize) };

    let screen_w = crate::graphics::width();
    let screen_h = crate::graphics::height();

    // Center the image
    let start_x = (screen_w.saturating_sub(w)) / 2;
    let start_y = (screen_h.saturating_sub(h)) / 2;

    for y in 0..h {
        if start_y + y >= screen_h { break; }
        for x in 0..w {
            if start_x + x >= screen_w { break; }
            let color = buffer[(y * w + x) as usize];
            crate::graphics::put_pixel(start_x + x, start_y + y, color);
        }
    }

    0
}

/// SYS_GETTICKS: Get system uptime in milliseconds
fn sys_getticks() -> u64 {
    crate::interrupts::TICK_COUNT.load(core::sync::atomic::Ordering::Relaxed) * 10
}

/// SYS_GETKEY: Get next raw scancode from keyboard buffer. Returns 0 if empty.
fn sys_getkey() -> u64 {
    crate::task::keyboard::pop_scancode().unwrap_or(0) as u64
}

// =============================================================================
// Filesystem
// =============================================================================

/// SYS_UNLINK: (path_ptr, path_len)
fn sys_unlink(name_ptr: u64, name_len: u64) -> u64 {
    match user_str(name_ptr, name_len) {
        Some(name) if crate::fs::delete_file(&name) => 0,
        _ => ERR,
    }
}

/// SYS_RENAME: (old_ptr, old_len, new_ptr) - the new name is NUL-terminated.
fn sys_rename(old_ptr: u64, old_len: u64, new_ptr: u64) -> u64 {
    let (Some(old_name), Some(new_name)) = (user_str(old_ptr, old_len), user_cstr(new_ptr)) else { return ERR };
    if crate::fs::rename_file(&old_name, &new_name) { 0 } else { ERR }
}
