# Phase 10 Report: Foundations

Phase 10 removes the shortcuts that worked for the first nine phases but would
break as the system grows: a hard kernel size cap in the bootloader, memory that
was never freed, process state that was never cleaned up, and user programs that
could not start other programs or talk to each other properly.

Everything below is covered by `make test` (see "Testing").

## 1. Bootloader: no more kernel size cap

**Before:** stage2 loaded `KERNEL.BIN` to `0x10000` and copied exactly 256 KiB
to 1 MiB. Anything past 256 KiB was silently cut off (and past ~384 KiB the load
would have run into the boot page tables at `0x70000`). The kernel was already
at 201 KiB; after this phase it is ~310 KiB, so the old loader would no longer
boot it.

**Now:** each sector is read into a bounce buffer below 1 MiB and copied to its
final address above 1 MiB from *unreal mode* (DS/ES carry a cached 4 GiB limit
while the CPU is back in real mode, so BIOS calls still work). Unreal mode is
re-entered before every copy because BIOS code may reload the segment limits.
The kernel can now be as large as the floppy. Verified by booting an 820 KiB
kernel and checking its last byte.

stage2 also identity maps the first **1 GiB** (one full page directory of 2 MiB
pages) instead of 128 MiB, so the kernel can reach every physical frame it
allocates directly. `linker.ld` exports `_kernel_end` so the frame allocator
never hands out frames that overlap the kernel image.

## 2. Physical memory and address spaces

- `memory.rs`: `BitmapFrameAllocator` replaces the bump allocator. One bit per
  4 KiB frame below 1 GiB, built from the E820 map. It supports
  `deallocate_frame`, `allocate_contiguous(n)` (used by the RTL8139 RX buffer,
  which used to *assume* three consecutive allocations were contiguous), and
  `frame_stats()`.
- `vm.rs` (new): user address-space operations that edit page tables through the
  identity map, so no CR3 switching is needed: `new_address_space`,
  `ensure_user_range`, `translate`, `copy_to_user`, `clone_user_space` (fork)
  and `free_address_space`.

**User memory layout** — everything a process owns now lives in PML4 slot 1:

| Region | Address |
|---|---|
| ELF image | `0x80_0000_0000` |
| Stack (1 MiB, grows down) | top at `0x80_8000_0000` |
| brk heap | from `0x90_0000_0000` |
| anonymous mmap | from `0xA0_0000_0000` |

**Bug fixed:** the heap used to start at `0x10_0000_0000`, which is in PML4 slot
0 — shared by every address space. Two processes using `malloc` at the same
time got the *same* physical pages. brk and mmap also shared one region, so an
mmap could land inside what malloc believed was its heap; they are now separate.

## 3. Process life cycle

`process/mod.rs` was rewritten around a proper life cycle:

- **Exit and kill** turn a process into a *Zombie* that keeps its PID and exit
  status. Its children are re-parented to init (PID 1) or the kernel console,
  its file descriptors are closed, and its parent is woken.
- **Reaping** (`wait4`, or the kernel console for its own children) frees the
  kernel stack, every user page and page table, and the PML4.
- **`on_cpu`**: a process is only resumed elsewhere, or reaped, after the CPU
  that last ran it has switched to another stack. This closes a window where a
  dead process's kernel stack could be freed (or a live one resumed on two CPUs)
  while still in use.
- **Round-robin** scheduling now starts after the current process (it used to
  always pick the first ready process in the table).
- **Yield** has its own vector (`int 0x81`) so voluntary yields no longer count
  as timer ticks. Blocking syscalls (wait, pipes) mark the process Blocked and
  yield; wake-ups re-check their condition, so none can be lost.
- **Faults:** a page fault, #GP or invalid opcode in a user process kills that
  process (signal 11) instead of halting or panicking the kernel.
- **Wait statuses** use the Linux encoding (`WIFEXITED`, `WEXITSTATUS`,
  `WTERMSIG` in the new `sys/wait.h`).

### Leak check

The kernel console's `stress <program> <n>` command runs a program n times and
compares frame usage before and after. Results from the test run:

```
STRESS: 40 runs, frames before=16429 after=16429 (no leak)   # hello.elf
STRESS: 5 runs,  frames before=16429 after=16429 (no leak)   # forktest.elf (forks, execs, pipes)
STRESS: 5 runs,  frames before=16429 after=16429 (no leak)   # crash.elf (killed by a fault)
```

## 4. Syscalls

The syscall entry stub now saves **every** user register in a `SyscallFrame` on
the kernel stack.

**Bug fixed:** it used to save only rcx/r11/rbp/rdi/rsi/rdx, so r8–r10 were
clobbered by the Rust dispatcher. User code that kept a value in those
registers across a syscall broke — visibly, `parent.elf` printed
`PARENT: Received message: ` with an empty message.

The user RSP is also kept in the frame (not only in the per-CPU area), so a
syscall that blocks can resume after other processes made syscalls, or on a
different CPU.

New syscalls (Linux numbers where one exists): `fork` 57, `execve` 59 (with
argv on a SysV-style initial stack), `wait4` 61, `dup2` 33, `sched_yield` 24,
`getcwd` 79, `chdir` 80, `getuid/getgid/setuid/setgid` 102–106, `getppid` 110,
and custom `listdir` 401. All user pointers are range-checked.

## 5. Files, pipes and credentials

- **Per-process identity and working directory.** uid, gid and cwd live in each
  process (inherited by children) instead of global variables. Paths are
  resolved relative to the caller's cwd. The kernel console has its own context
  (`su`, `cd`, `pwd`).
- **Streaming reads.** `open()` read-only returns a handle that reads from disk
  on demand (`OpenFile` trait; ext2 maps offsets to blocks, FAT32 resolves the
  cluster chain once and reads contiguous runs in one request). Previously every
  `open()` loaded the whole file into the kernel heap.
- **Writable files** honor `O_CREAT`, `O_TRUNC` and `O_APPEND`, check write
  permission at `open()` time, and are written back when the *last* reference
  is closed (including at process exit). Opening a missing file without
  `O_CREAT` now fails instead of silently creating an empty buffer.
- **Pipes** count their read and write ends: readers get EOF once all writers
  are closed, writers get an error once no reader is left, and both block
  instead of returning `-1` for "try again".

## 6. User space

- `crt0` passes `argc`/`argv` to `main`; `fopen` maps its mode to open flags.
- New programs: `init` (PID 1: starts the shell, reaps orphans), `sh` (builtins
  `cd pwd whoami help exit`, external commands via fork+exec+wait, `cmd1 | cmd2`,
  `> file`, `&`), `ls`, `cat`, `echo`, `wc`, and the tests `waittest`, `forktest`
  and `crash`.
- The kernel boots into `init.elf` when present. Typing `exit` in the user shell
  ends init and drops to the kernel console; `sh` there starts a new user shell.

## Testing

`make test` builds everything, boots QEMU headless and drives the shells over
the serial port (`tools/smoke_test.py`). It covers FAT32 and ext2 reads and
writes, a 1.5 MB streaming read, pipes, redirection, fork/exec/wait semantics,
memory isolation after fork, fault handling, credential checks, and the leak
checks above. Ad-hoc sessions: `tools/smoke_test.py "cmd1" "cmd2" ...`.

Result at the end of this phase: **36/36 steps pass**.

## Known limitations

- **DOOM was not re-tested**: the doomgeneric port sources (`doomgeneric/`,
  `Makefile.mynewos`) are not in the repository, so it cannot be built. The
  Makefile now skips it when the sources are missing.
- Only the boot CPU runs processes: the Application Processors never start a
  LAPIC timer. The scheduler is written to be safe on several CPUs, but that
  path is untested.
- `fork` copies all memory (no copy-on-write) and the 1 MiB stack is mapped
  eagerly.
- Files opened for writing are still buffered whole in memory until closed.
- A bad user pointer that faults while the kernel holds a lock still kills the
  process, but that lock may stay held.
- Shrinking the heap with `brk` keeps the pages until the process exits.
