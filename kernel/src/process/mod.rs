/// Process management: load ELF binaries into isolated address spaces, schedule
/// them round-robin on Ring 3, and handle the fork/exec/exit/wait life cycle.
///
/// Life cycle: a process that exits (or is killed) becomes a Zombie that keeps
/// its PID, exit status, kernel stack and address space until it is reaped -
/// by its parent through wait(), or by the kernel console for processes whose
/// parent is the kernel (PID 0). Reaping frees the kernel stack, every user
/// page and page table, and the PML4.
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;
use lazy_static::lazy_static;
use x86_64::instructions::interrupts::without_interrupts;
use crate::fs::Creds;
use crate::gdt;
use crate::ipc::FileDescriptor;
use crate::vm;

/// Next PID to assign (starts at 1; 0 = kernel)
static NEXT_PID: AtomicUsize = AtomicUsize::new(1);

const KERNEL_STACK_SIZE: usize = 64 * 1024;
const STACK_CANARY: u64 = 0xDEADBEEF_CAFEBABE;

/// Software interrupt used to give up the CPU from kernel code (see context_switch.s)
pub const YIELD_VECTOR: u8 = 0x81;

/// Wait statuses use the Linux encoding: exit code in bits 8..15 for a normal
/// exit, or the terminating signal number in bits 0..6.
pub fn exit_status(code: u8) -> i64 { (code as i64) << 8 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Ready,
    Running,
    Blocked,
    /// Stopped by a signal (SIGSTOP/SIGTSTP/...) until SIGCONT
    Stopped(u8),
    Zombie(i64),
}

/// Register frame built by the timer/yield entry stubs in context_switch.s.
#[repr(C)]
#[derive(Default)]
pub struct InterruptFrame {
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64,
    pub r11: u64, pub r10: u64, pub r9:  u64, pub r8:  u64,
    pub rbp: u64, pub rdi: u64, pub rsi: u64, pub rdx: u64,
    pub rcx: u64, pub rbx: u64, pub rax: u64,
    pub sentinel: u64,
    pub error_code: u64,
    pub rip: u64, pub cs:  u64, pub rflags: u64, pub rsp:  u64, pub ss:  u64,
}

/// User register state saved by the SYSCALL entry stub (syscall/mod.rs).
/// Field order matches the push order there (last pushed = first field).
#[repr(C)]
#[derive(Default)]
pub struct SyscallFrame {
    pub rax: u64, pub r9: u64, pub r8: u64, pub r10: u64,
    pub rdx: u64, pub rsi: u64, pub rdi: u64,
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64,
    pub rbx: u64, pub rbp: u64,
    pub r11: u64,      // user RFLAGS
    pub rcx: u64,      // user RIP
    pub user_rsp: u64,
}

/// FPU/SSE register state (FXSAVE format). The kernel is built soft-float and
/// never touches these registers, so the live state always belongs to the last
/// process that ran on the CPU; schedule() saves and restores it on switches.
#[repr(C, align(16))]
#[derive(Clone)]
pub struct FpuState(pub [u8; 512]);

impl FpuState {
    /// The state after FNINIT with default SSE control: all exceptions masked.
    pub fn initial() -> Self {
        let mut s = FpuState([0; 512]);
        s.0[0..2].copy_from_slice(&0x037Fu16.to_le_bytes());   // FCW
        s.0[24..28].copy_from_slice(&0x1F80u32.to_le_bytes()); // MXCSR
        s
    }

    /// Capture this CPU's live FPU/SSE registers.
    pub fn save(&mut self) {
        unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) self.0.as_mut_ptr()); }
    }

    /// Load this state into the CPU's FPU/SSE registers.
    pub fn restore(&self) {
        unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) self.0.as_ptr()); }
    }
}

/// A lazily populated region of user memory created by mmap. Pages are filled on
/// first touch: zeroed (Anon) or read from the file (File, private copy).
#[derive(Clone)]
pub struct Vma {
    pub start: u64,
    pub end:   u64,
    pub kind:  VmaKind,
}

#[derive(Clone)]
pub enum VmaKind {
    Anon,
    /// `offset` is the file position that corresponds to `start`
    File { file: alloc::sync::Arc<dyn crate::fs::OpenFile>, offset: u64 },
}

pub struct Process {
    pub pid:          usize,
    /// Parent PID; 0 means the kernel console is the parent
    pub ppid:         usize,
    pub name:         String,
    pub state:        ProcessState,
    pub cr3:          u64,                     // Physical address of this process's PML4
    pub kernel_stack: Box<[u8]>,               // Ring 0 stack allocation
    pub kernel_rsp:   u64,                     // RSP referencing the InterruptFrame
    pub fd_table:     Vec<Option<FileDescriptor>>,
    pub heap_end:     u64,                     // Current program break (brk)
    pub mmap_end:     u64,                     // Next free address for mmap
    /// mmap regions. The stack and the brk heap are implicit lazy regions.
    pub vmas:         Vec<Vma>,
    pub uid:          u16,
    pub gid:          u16,
    pub cwd:          String,
    /// Process group (job) - signals from the terminal go to a whole group
    pub pgid:         usize,
    /// Signal state: bit n = signal n
    pub pending:      u64,
    pub blocked:      u64,
    /// SIG_DFL (0), SIG_IGN (1) or a user handler address, per signal
    pub handlers:     [u64; 32],
    /// User code that calls rt_sigreturn when a handler returns
    pub restorer:     u64,
    /// Saved FPU/SSE registers while the process is not running
    pub fpu:          Box<FpuState>,
    /// CPU (LAPIC id) the process last ran on
    pub cpu:          u32,
    /// A stop has been reported to the parent by waitpid(WUNTRACED)
    pub stop_reported: bool,
    /// True while some CPU may still be executing on this process's kernel stack.
    /// Set when the process is scheduled in; cleared by the next schedule on that
    /// CPU after it switched away. A Ready process is only picked when it is not
    /// on a CPU, and a Zombie is only reaped when it is not on a CPU.
    pub on_cpu:       bool,
}

/// Global process table
lazy_static! {
    pub static ref PROCESS_TABLE: Mutex<Vec<Process>> = Mutex::new(Vec::new());
}

/// What a new process inherits from whoever creates it.
pub struct SpawnContext {
    pub ppid: usize,
    pub creds: Creds,
    pub cwd: String,
    pub fd_table: Vec<Option<FileDescriptor>>,
    /// Process group to join; None starts a new group led by the new process
    pub pgid: Option<usize>,
}

impl SpawnContext {
    /// The calling process on this CPU, or the kernel console.
    pub fn current() -> Self {
        let pid = current_pid();
        if pid != 0 {
            let ctx = without_interrupts(|| {
                PROCESS_TABLE.lock().iter().find(|p| p.pid == pid).map(|p| SpawnContext {
                    ppid: pid,
                    creds: Creds { uid: p.uid, gid: p.gid },
                    cwd: p.cwd.clone(),
                    fd_table: p.fd_table.clone(),
                    pgid: Some(p.pgid),
                })
            });
            if let Some(ctx) = ctx {
                return ctx;
            }
        }
        let k = crate::fs::KERNEL_CONTEXT.lock();
        SpawnContext {
            ppid: 0,
            creds: k.creds,
            cwd: k.cwd.clone(),
            fd_table: alloc::vec![
                Some(FileDescriptor::StandardInput),
                Some(FileDescriptor::StandardOutput),
                Some(FileDescriptor::StandardError),
            ],
            pgid: None,
        }
    }
}

pub fn current_pid() -> usize {
    gdt::get_per_cpu().current_pid
}

// ---------------------------------------------------------------------------
// Program images
// ---------------------------------------------------------------------------

struct Image {
    cr3: u64,
    entry: u64,
    rsp: u64,
}

/// Build a fresh address space containing the ELF image and an argv stack.
fn load_image(elf: &[u8], argv: &[String]) -> Result<Image, &'static str> {
    let cr3 = vm::new_address_space().map_err(|_| "Out of memory")?;
    match build_image(cr3, elf, argv) {
        Ok((entry, rsp)) => Ok(Image { cr3, entry, rsp }),
        Err(e) => {
            vm::free_address_space(cr3);
            Err(e)
        }
    }
}

fn build_image(cr3: u64, elf: &[u8], argv: &[String]) -> Result<(u64, u64), &'static str> {
    let info = crate::elf::parse(elf).map_err(|e| {
        crate::serial_println!("PROCESS: ELF parse failed: {:?}", e);
        "Invalid ELF binary"
    })?;

    let stack_bottom = vm::USER_STACK_TOP - vm::USER_STACK_MAX;
    for seg in &info.segments {
        if !vm::is_user_range(seg.vaddr, seg.memsz) || seg.vaddr + seg.memsz > stack_bottom {
            return Err("ELF segment outside user memory");
        }
        vm::ensure_user_range(cr3, seg.vaddr, seg.memsz).map_err(|_| "Out of memory")?;
        vm::copy_to_user(cr3, seg.vaddr, &elf[seg.offset as usize..(seg.offset + seg.filesz) as usize])
            .map_err(|_| "ELF load failed")?;
        // Zero the .bss tail explicitly (the page may be shared with another segment)
        let zeros = [0u8; 256];
        let mut addr = seg.vaddr + seg.filesz;
        while addr < seg.vaddr + seg.memsz {
            let n = core::cmp::min(zeros.len() as u64, seg.vaddr + seg.memsz - addr);
            vm::copy_to_user(cr3, addr, &zeros[..n as usize]).map_err(|_| "ELF load failed")?;
            addr += n;
        }
    }

    // The rest of the stack is allocated on first touch (see resolve_user_fault)
    let rsp = setup_user_stack(cr3, argv)?;
    Ok((info.entry, rsp))
}

/// Lay out argc/argv on the new stack the way the SysV ABI expects at _start:
/// [rsp] = argc, then argv pointers, NULL, envp NULL, auxv AT_NULL; strings above.
fn setup_user_stack(cr3: u64, argv: &[String]) -> Result<u64, &'static str> {
    let fail = |_| "Failed to build user stack";
    // Map the pages argv will occupy (plus room for the program's first frames)
    let strings: u64 = argv.iter().map(|a| a.len() as u64 + 1).sum();
    let needed = strings + (argv.len() as u64 + 5) * 8 + 4096;
    if needed > vm::USER_STACK_MAX / 2 { return Err("Argument list too long"); }
    vm::ensure_user_range(cr3, vm::USER_STACK_TOP - needed, needed).map_err(fail)?;
    let mut sp = vm::USER_STACK_TOP;
    let mut ptrs = Vec::with_capacity(argv.len());
    for arg in argv {
        sp -= arg.len() as u64 + 1;
        vm::copy_to_user(cr3, sp, arg.as_bytes()).map_err(fail)?;
        vm::copy_to_user(cr3, sp + arg.len() as u64, &[0]).map_err(fail)?;
        ptrs.push(sp);
    }

    let mut words: Vec<u64> = Vec::with_capacity(ptrs.len() + 5);
    words.push(argv.len() as u64);
    words.extend_from_slice(&ptrs);
    words.extend_from_slice(&[0, 0, 0, 0]); // argv NULL, envp NULL, auxv AT_NULL pair

    sp = (sp - words.len() as u64 * 8) & !0xF;
    let bytes = unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 8) };
    vm::copy_to_user(cr3, sp, bytes).map_err(fail)?;
    Ok(sp)
}

/// Allocate a kernel stack with `frame` on top, ready for the context switch stub.
fn new_kernel_stack(frame: InterruptFrame) -> (Box<[u8]>, u64) {
    let stack = alloc::vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice();
    let top = (stack.as_ptr() as u64 + stack.len() as u64) & !0xF;
    let frame_ptr = (top - core::mem::size_of::<InterruptFrame>() as u64) as *mut InterruptFrame;
    unsafe {
        (stack.as_ptr() as *mut u64).write_volatile(STACK_CANARY);
        core::ptr::write(frame_ptr, frame);
    }
    (stack, frame_ptr as u64)
}

fn user_frame(rip: u64, rsp: u64) -> InterruptFrame {
    InterruptFrame {
        sentinel: 0x12345678,
        rip,
        cs: gdt::get_user_code_selector().0 as u64,
        rflags: 0x202, // Interrupts enabled
        rsp,
        ss: gdt::get_user_data_selector().0 as u64,
        ..Default::default()
    }
}

/// Spawn a new process running `elf` with the given argv.
pub fn spawn(elf: &[u8], name: &str, argv: &[String], ctx: SpawnContext) -> Result<usize, &'static str> {
    let image = load_image(elf, argv)?;
    let (kernel_stack, kernel_rsp) = new_kernel_stack(user_frame(image.entry, image.rsp));
    let pid = NEXT_PID.fetch_add(1, Ordering::SeqCst);

    let proc = Process {
        pid,
        ppid: ctx.ppid,
        name: String::from(name),
        state: ProcessState::Ready,
        cr3: image.cr3,
        kernel_stack,
        kernel_rsp,
        fd_table: ctx.fd_table,
        heap_end: vm::USER_HEAP_BASE,
        mmap_end: vm::USER_MMAP_BASE,
        vmas: Vec::new(),
        uid: ctx.creds.uid,
        gid: ctx.creds.gid,
        cwd: ctx.cwd,
        pgid: ctx.pgid.unwrap_or(pid),
        pending: 0,
        blocked: 0,
        handlers: [crate::signal::SIG_DFL; 32],
        restorer: 0,
        fpu: Box::new(FpuState::initial()),
        cpu: 0,
        stop_reported: false,
        on_cpu: false,
    };
    without_interrupts(|| PROCESS_TABLE.lock().push(proc));
    crate::serial_println!(
        "PROCESS: Spawned PID {} ({}) CR3={:#x} entry={:#x} rsp={:#x}",
        pid, name, image.cr3, image.entry, image.rsp
    );
    Ok(pid)
}

/// fork(): duplicate the calling process. The child resumes from the same
/// syscall with a return value of 0.
pub fn fork_current(frame: &SyscallFrame) -> Result<usize, &'static str> {
    let me = current_pid();
    let parent = without_interrupts(|| {
        PROCESS_TABLE.lock().iter().find(|p| p.pid == me).map(|p| {
            (p.cr3, p.name.clone(), p.fd_table.clone(), p.heap_end, p.mmap_end, p.vmas.clone(),
             p.uid, p.gid, p.cwd.clone(), p.pgid, p.blocked, p.handlers, p.restorer)
        })
    });
    let (parent_cr3, name, fd_table, heap_end, mmap_end, vmas, uid, gid, cwd, pgid, blocked, handlers, restorer) =
        parent.ok_or("No current process")?;

    // Share every page copy-on-write instead of copying memory
    let cr3 = vm::new_address_space().map_err(|_| "Out of memory")?;
    let shared = vm::share_user_space(parent_cr3, cr3);
    // The parent's pages just became read-only: drop its stale writable TLB entries
    unsafe { write_cr3(parent_cr3); }
    if shared.is_err() {
        vm::free_address_space(cr3);
        return Err("Out of memory");
    }

    let mut regs = user_frame(frame.rcx, frame.user_rsp);
    regs.rflags = frame.r11 | 0x200;
    regs.rax = 0; // fork() returns 0 in the child
    regs.rbx = frame.rbx; regs.rcx = frame.rcx; regs.rdx = frame.rdx;
    regs.rsi = frame.rsi; regs.rdi = frame.rdi; regs.rbp = frame.rbp;
    regs.r8 = frame.r8; regs.r9 = frame.r9; regs.r10 = frame.r10; regs.r11 = frame.r11;
    regs.r12 = frame.r12; regs.r13 = frame.r13; regs.r14 = frame.r14; regs.r15 = frame.r15;
    let (kernel_stack, kernel_rsp) = new_kernel_stack(regs);

    // The child starts with the parent's FPU/SSE registers (live on this CPU)
    let mut fpu = Box::new(FpuState::initial());
    fpu.save();

    let pid = NEXT_PID.fetch_add(1, Ordering::SeqCst);
    let child = Process {
        pid, ppid: me, name, state: ProcessState::Ready, cr3, kernel_stack, kernel_rsp,
        fd_table, heap_end, mmap_end, vmas, uid, gid, cwd,
        pgid, pending: 0, blocked, handlers, restorer, fpu, cpu: 0, stop_reported: false,
        on_cpu: false,
    };
    // If the parent was killed meanwhile, the child must not be left behind
    // with a dead parent PID: init (or the kernel) adopts it.
    let mut child = child;
    without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        let parent_alive = table.iter().any(|p| p.pid == me && !matches!(p.state, ProcessState::Zombie(_)));
        if !parent_alive {
            let init_alive = table.iter().any(|p| p.pid == 1 && !matches!(p.state, ProcessState::Zombie(_)));
            child.ppid = if init_alive { 1 } else { 0 };
        }
        table.push(child);
    });
    crate::serial_println!("PROCESS: PID {} forked child PID {}", me, pid);
    Ok(pid)
}

/// execve(): replace the calling process's program. On success the syscall
/// returns into the new program's entry point (by rewriting `frame`).
pub fn exec_current(frame: &mut SyscallFrame, elf: &[u8], name: &str, argv: &[String]) -> Result<(), &'static str> {
    let image = load_image(elf, argv)?;
    let me = current_pid();
    let old_cr3 = without_interrupts(|| {
        PROCESS_TABLE.lock().iter_mut().find(|p| p.pid == me).map(|p| {
            p.name = String::from(name);
            p.heap_end = vm::USER_HEAP_BASE;
            p.mmap_end = vm::USER_MMAP_BASE;
            p.vmas.clear();
            // Caught signals go back to their default action; ignored stay ignored
            for h in p.handlers.iter_mut() {
                if *h != crate::signal::SIG_IGN { *h = crate::signal::SIG_DFL; }
            }
            p.restorer = 0;
            core::mem::replace(&mut p.cr3, image.cr3)
        })
    });
    let Some(old_cr3) = old_cr3 else {
        vm::free_address_space(image.cr3);
        return Err("No current process");
    };

    // Switch to the new address space, then release the old one
    unsafe { write_cr3(image.cr3); }
    vm::free_address_space(old_cr3);
    FpuState::initial().restore(); // the new program starts with clean FPU/SSE state

    *frame = SyscallFrame { rcx: image.entry, r11: 0x202, user_rsp: image.rsp, ..Default::default() };
    crate::serial_println!("PROCESS: PID {} exec'd {} (entry={:#x})", me, name, image.entry);
    Ok(())
}

// ---------------------------------------------------------------------------
// Demand paging
// ---------------------------------------------------------------------------

/// How a not-yet-present user page gets its contents.
enum Backing {
    Zero,
    File(alloc::sync::Arc<dyn crate::fs::OpenFile>, u64),
}

/// Handle a page fault at `addr` in the calling process: allocate a lazy page
/// (stack, heap, mmap) or break copy-on-write sharing. Returns false if the
/// access is invalid (the caller then kills the process).
pub fn resolve_user_fault(addr: u64, write: bool) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    let me = current_pid();
    if me == 0 || !vm::is_user_range(addr, 1) {
        return false;
    }
    let page = addr & !0xFFF;

    let found = without_interrupts(|| {
        PROCESS_TABLE.lock().iter().find(|p| p.pid == me).map(|p| {
            let in_stack = (vm::USER_STACK_TOP - vm::USER_STACK_MAX..vm::USER_STACK_TOP).contains(&page);
            let in_heap = (vm::USER_HEAP_BASE..p.heap_end).contains(&page);
            let backing = if in_stack || in_heap {
                Some(Backing::Zero)
            } else {
                p.vmas.iter().find(|v| v.start <= page && page < v.end).map(|v| match &v.kind {
                    VmaKind::Anon => Backing::Zero,
                    VmaKind::File { file, offset } => Backing::File(file.clone(), offset + (page - v.start)),
                })
            };
            (p.cr3, backing)
        })
    });
    let Some((cr3, backing)) = found else { return false };

    let ok = match vm::lookup(cr3, page) {
        Some((_, flags)) => {
            if !write || flags.contains(PageTableFlags::WRITABLE) {
                true // already present (stale TLB entry): just retry
            } else if flags.contains(vm::COW) {
                vm::break_cow(cr3, page).is_ok()
            } else {
                false // write to a read-only page
            }
        }
        None => match backing {
            None => false,
            Some(Backing::Zero) => vm::ensure_user_page(cr3, page).is_ok(),
            Some(Backing::File(file, offset)) => match crate::memory::alloc_user_frame() {
                Some(frame) => {
                    // Bytes past the end of the file stay zero
                    let buf = unsafe { core::slice::from_raw_parts_mut(crate::memory::phys_to_virt(frame), 4096) };
                    file.read_at(offset, buf);
                    vm::map_user_frame(cr3, page, frame).is_ok()
                }
                None => false,
            },
        },
    };
    if ok && cr3 == read_cr3() {
        vm::flush_page(page);
    }
    ok
}

/// Make sure [addr, addr+len) is mapped (and writable if `write`) before the
/// kernel touches it, so syscalls never take page faults while holding locks.
pub fn prefault(addr: u64, len: u64, write: bool) -> bool {
    use x86_64::structures::paging::PageTableFlags;
    if len == 0 { return true; }
    if !vm::is_user_range(addr, len) { return false; }
    let me = current_pid();
    let cr3 = without_interrupts(|| PROCESS_TABLE.lock().iter().find(|p| p.pid == me).map(|p| p.cr3));
    let Some(cr3) = cr3 else { return false };
    let mut page = addr & !0xFFF;
    while page < addr + len {
        let ready = match vm::lookup(cr3, page) {
            Some((_, flags)) => !write || flags.contains(PageTableFlags::WRITABLE),
            None => false,
        };
        if !ready && !resolve_user_fault(page, write) {
            return false;
        }
        page += 4096;
    }
    true
}

/// munmap(): remove [start, end) from the calling process's mmap regions and
/// drop any pages mapped there.
pub fn unmap_current(start: u64, end: u64) {
    let me = current_pid();
    let cr3 = without_interrupts(|| {
        let mut table = PROCESS_TABLE.lock();
        let p = table.iter_mut().find(|p| p.pid == me)?;
        let mut kept = Vec::new();
        for v in p.vmas.drain(..) {
            if v.end <= start || v.start >= end {
                kept.push(v);
                continue;
            }
            // Keep the parts of the region outside [start, end)
            if v.start < start {
                kept.push(Vma { start: v.start, end: start, kind: v.kind.clone() });
            }
            if v.end > end {
                let kind = match &v.kind {
                    VmaKind::Anon => VmaKind::Anon,
                    VmaKind::File { file, offset } => VmaKind::File { file: file.clone(), offset: offset + (end - v.start) },
                };
                kept.push(Vma { start: end, end: v.end, kind });
            }
        }
        p.vmas = kept;
        Some(p.cr3)
    });
    if let Some(cr3) = cr3 {
        vm::unmap_range(cr3, start, end);
        unsafe { write_cr3(cr3); } // flush the TLB
    }
}

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

/// Timer interrupt (vector 32): count the tick, then pick the next context.
#[no_mangle]
pub extern "C" fn process_schedule(old_rsp: u64) -> u64 {
    crate::apic::end_of_interrupt();
    // Every CPU has a timer; the boot CPU keeps time and watches the console
    // for Ctrl-C / Ctrl-Z even when no process is reading it
    if crate::apic::local_id() == 0 {
        crate::interrupts::TICK_COUNT.fetch_add(1, Ordering::Relaxed);
        crate::console::pump();
        crate::net::tick();
    }
    schedule(old_rsp)
}

/// Voluntary yield (int YIELD_VECTOR) from kernel code.
#[no_mangle]
pub extern "C" fn process_yield(old_rsp: u64) -> u64 {
    schedule(old_rsp)
}

/// Give up the CPU. Used by blocking syscalls after marking the process Blocked,
/// and by exit after marking it a Zombie.
pub fn yield_now() {
    unsafe { core::arch::asm!("int 0x81"); }
}

fn schedule(old_rsp: u64) -> u64 {
    let per_cpu = gdt::get_per_cpu();

    // Safety Guard: If the core hasn't finished GDT/TSS init, do not attempt to schedule.
    if per_cpu.tss_ptr == 0 {
        return old_rsp;
    }

    // Interrupts are off here and every other holder of this lock disables them,
    // so this cannot deadlock against code interrupted on this CPU.
    let mut table = PROCESS_TABLE.lock();
    let current_pid = per_cpu.current_pid;

    // The process this CPU switched away from last time is now fully off its
    // kernel stack: it may be resumed elsewhere, or reaped if it is a zombie.
    if per_cpu.left_pid != 0 {
        let left = core::mem::replace(&mut per_cpu.left_pid, 0);
        let mut zombie_parent = None;
        if let Some(p) = table.iter_mut().find(|p| p.pid == left) {
            p.on_cpu = false;
            if let ProcessState::Zombie(_) = p.state {
                zombie_parent = Some(p.ppid);
            }
        }
        if let Some(ppid) = zombie_parent {
            wake(&mut table, ppid);
        }
    }

    // Save the interrupted context
    let mut current_idx = None;
    if current_pid != 0 {
        if let Some(i) = table.iter().position(|p| p.pid == current_pid) {
            let p = &mut table[i];
            let canary = unsafe { (p.kernel_stack.as_ptr() as *const u64).read_volatile() };
            if canary != STACK_CANARY {
                crate::serial_println!("PANIC [CPU {}]: Kernel stack overflow detected on PID {}!",
                    crate::apic::local_id(), p.pid);
            }
            p.kernel_rsp = old_rsp;
            if p.state == ProcessState::Running {
                p.state = ProcessState::Ready;
            }
            current_idx = Some(i);
        }
    } else {
        // Interrupted the kernel console thread; stash its stack pointer
        per_cpu.shell_rsp = old_rsp;
    }

    // Round-robin: look at the processes after the current one first
    let n = table.len();
    let start = current_idx.map_or(0, |i| i + 1);
    let next = (0..n).map(|k| (start + k) % n).find(|&i| {
        let p = &table[i];
        p.state == ProcessState::Ready && (!p.on_cpu || p.pid == current_pid)
    });

    // Leaving the current process: keep its FPU/SSE registers
    let switching = next.map_or(true, |i| table[i].pid != current_pid);
    if switching {
        if let Some(ci) = current_idx {
            table[ci].fpu.save();
        }
    }

    match next {
        Some(i) => {
            let p = &mut table[i];
            if p.pid != current_pid && current_pid != 0 {
                per_cpu.left_pid = current_pid;
            }
            if switching {
                p.fpu.restore();
            }
            p.state = ProcessState::Running;
            p.on_cpu = true;
            p.cpu = crate::apic::local_id();
            per_cpu.current_pid = p.pid;

            // Future interrupts and syscalls from Ring 3 use this process's kernel stack
            let kstack_top = (p.kernel_stack.as_ptr() as u64 + p.kernel_stack.len() as u64) & !0xF;
            gdt::set_tss_rsp0(kstack_top);
            per_cpu.kernel_stack = kstack_top;

            unsafe { write_cr3(p.cr3); }
            p.kernel_rsp
        }
        None => {
            let shell_rsp = per_cpu.shell_rsp;
            if shell_rsp == 0 {
                // Nothing else to run on this CPU: keep going with what we have
                return old_rsp;
            }
            if current_pid != 0 {
                per_cpu.left_pid = current_pid;
            }
            per_cpu.current_pid = 0;
            unsafe { write_cr3(crate::memory::KERNEL_PML4); }
            shell_rsp
        }
    }
}

fn wake(table: &mut Vec<Process>, pid: usize) {
    if let Some(p) = table.iter_mut().find(|p| p.pid == pid) {
        if p.state == ProcessState::Blocked {
            p.state = ProcessState::Ready;
        }
    }
}

/// Wake every blocked process (they re-check their wait condition).
pub fn wake_blocked() {
    without_interrupts(|| {
        for p in PROCESS_TABLE.lock().iter_mut() {
            if p.state == ProcessState::Blocked {
                p.state = ProcessState::Ready;
            }
        }
    });
}

/// Mark the calling process Blocked. It stops being scheduled at its next
/// yield until something wakes it. Callers re-check their condition after
/// blocking (and before yielding) so a wake-up cannot be lost.
pub fn block_current() {
    set_current_state(ProcessState::Blocked);
}

/// Undo block_current() when the condition became true before yielding.
pub fn unblock_current() {
    set_current_state(ProcessState::Running);
}

fn set_current_state(state: ProcessState) {
    let me = current_pid();
    without_interrupts(|| {
        if let Some(p) = PROCESS_TABLE.lock().iter_mut().find(|p| p.pid == me) {
            if !matches!(p.state, ProcessState::Zombie(_)) {
                p.state = state;
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Exit, kill, wait and reaping
// ---------------------------------------------------------------------------

/// Turn `pid` into a zombie with `status`. Re-parents its children to init (or
/// the kernel), wakes its parent, and returns its file descriptors so the caller
/// can drop them after releasing the table lock (closing pipes and flushing
/// files takes other locks).
fn mark_exited(table: &mut Vec<Process>, pid: usize, status: i64) -> Vec<Option<FileDescriptor>> {
    let init_alive = pid != 1 && table.iter().any(|p| p.pid == 1 && !matches!(p.state, ProcessState::Zombie(_)));
    let new_parent = if init_alive { 1 } else { 0 };
    let mut orphaned_zombie = false;
    for child in table.iter_mut().filter(|c| c.ppid == pid) {
        child.ppid = new_parent;
        orphaned_zombie |= matches!(child.state, ProcessState::Zombie(_));
    }
    if orphaned_zombie && new_parent != 0 {
        wake(table, new_parent);
    }

    let Some(p) = table.iter_mut().find(|p| p.pid == pid) else { return Vec::new() };
    p.state = ProcessState::Zombie(status);
    p.pending = 0;
    let fds = core::mem::take(&mut p.fd_table);
    let ppid = p.ppid;
    wake(table, ppid);
    if let Some(pi) = table.iter().position(|p| p.pid == ppid) {
        crate::signal::post(table, pi, crate::signal::SIGCHLD);
    }
    fds
}

fn describe_status(status: i64) -> String {
    if status & 0x7F == 0 {
        alloc::format!("exited with code {}", (status >> 8) & 0xFF)
    } else {
        alloc::format!("was killed by signal {}", status & 0x7F)
    }
}

/// Terminate the calling process with a wait status and switch away for good.
pub fn exit_current(status: i64) -> ! {
    let pid = current_pid();
    let fds = without_interrupts(|| mark_exited(&mut PROCESS_TABLE.lock(), pid, status));
    drop(fds);
    crate::serial_println!("PROCESS: PID {} {}", pid, describe_status(status));

    yield_now();
    // A zombie is never scheduled again
    loop { x86_64::instructions::hlt(); }
}


/// Free everything a reaped process still owns.
fn destroy(p: Process) {
    vm::free_address_space(p.cr3);
    drop(p); // kernel stack and any remaining descriptors
}

/// Take a reapable zombie out of the table: a child of `parent` matching `pid_sel`
/// (-1 = any) that no CPU is still running on.
fn take_zombie(table: &mut Vec<Process>, parent: usize, pid_sel: i64) -> Option<Process> {
    let i = table.iter().position(|p| {
        p.ppid == parent
            && (pid_sel == -1 || p.pid as i64 == pid_sel)
            && matches!(p.state, ProcessState::Zombie(_))
            && !p.on_cpu
    })?;
    Some(table.remove(i))
}

pub enum WaitResult {
    Reaped(usize, i64),
    /// WUNTRACED: a child stopped (status encodes the stop signal)
    Stopped(usize, i64),
    StillRunning, // WNOHANG and no child has changed state yet
    NoChildren,
    Interrupted,  // a signal arrived while waiting (EINTR)
}

pub const WNOHANG: u64 = 1;
pub const WUNTRACED: u64 = 2;

/// waitpid() for the calling process. `pid_sel`: > 0 that child, -1 any child,
/// 0 any child in the caller's process group, < -1 any child in group -pid_sel.
/// Blocks until a matching child exits (or stops, with WUNTRACED) unless WNOHANG.
pub fn wait(pid_sel: i64, options: u64) -> WaitResult {
    let me = current_pid();
    loop {
        enum Step { Got(Process), Stopped(usize, i64), NoChildren, NoHang, Interrupted, Block }
        let step = without_interrupts(|| {
            let mut table = PROCESS_TABLE.lock();
            let my_pgid = table.iter().find(|p| p.pid == me).map_or(0, |p| p.pgid);
            let matches = |p: &Process| p.ppid == me && match pid_sel {
                -1 => true,
                0 => p.pgid == my_pgid,
                s if s > 0 => p.pid as i64 == s,
                s => p.pgid as i64 == -s,
            };
            if !table.iter().any(|p| matches(p)) {
                return Step::NoChildren;
            }
            if let Some(i) = table.iter().position(|p| matches(p) && matches!(p.state, ProcessState::Zombie(_)) && !p.on_cpu) {
                return Step::Got(table.remove(i));
            }
            if options & WUNTRACED != 0 {
                if let Some(p) = table.iter_mut().find(|p| matches(p) && matches!(p.state, ProcessState::Stopped(_)) && !p.stop_reported) {
                    p.stop_reported = true;
                    let sig = match p.state { ProcessState::Stopped(s) => s as i64, _ => 0 };
                    return Step::Stopped(p.pid, (sig << 8) | 0x7F);
                }
            }
            if options & WNOHANG != 0 {
                return Step::NoHang;
            }
            let Some(p) = table.iter_mut().find(|p| p.pid == me) else { return Step::NoChildren };
            if crate::signal::deliverable(p) {
                return Step::Interrupted;
            }
            // Still holding the lock, so a child cannot exit between the check and this
            p.state = ProcessState::Blocked;
            Step::Block
        });
        match step {
            Step::Got(z) => {
                let (pid, status) = (z.pid, match z.state { ProcessState::Zombie(s) => s, _ => 0 });
                destroy(z);
                return WaitResult::Reaped(pid, status);
            }
            Step::Stopped(pid, status) => return WaitResult::Stopped(pid, status),
            Step::NoChildren => return WaitResult::NoChildren,
            Step::NoHang => return WaitResult::StillRunning,
            Step::Interrupted => return WaitResult::Interrupted,
            Step::Block => yield_now(),
        }
    }
}

/// Reap every exited child of the kernel console. Returns (pid, status) pairs.
pub fn reap_kernel_children() -> Vec<(usize, i64)> {
    let mut reaped = Vec::new();
    loop {
        let z = without_interrupts(|| take_zombie(&mut PROCESS_TABLE.lock(), 0, -1));
        let Some(z) = z else { break };
        let status = match z.state { ProcessState::Zombie(s) => s, _ => 0 };
        reaped.push((z.pid, status));
        destroy(z);
    }
    reaped
}

/// Block the kernel console until child `pid` exits; returns its wait status.
/// Other exited kernel children are reaped along the way.
pub fn wait_kernel_child(pid: usize) -> i64 {
    loop {
        for (reaped, status) in reap_kernel_children() {
            if reaped == pid {
                return status;
            }
        }
        let exists = without_interrupts(|| PROCESS_TABLE.lock().iter().any(|p| p.pid == pid));
        if !exists {
            return 0; // re-parented away or already reaped
        }
        x86_64::instructions::interrupts::enable_and_hlt();
    }
}

// ---- CR3 helpers ----

pub fn read_cr3() -> u64 {
    let cr3: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3); }
    cr3 & !0xFFF
}

unsafe fn write_cr3(val: u64) {
    unsafe { core::arch::asm!("mov cr3, {}", in(reg) val); }
}
