# Phases 11–14 Report: Virtual Memory, Signals, SMP, TCP

These four phases build on the Phase 10 foundations. Each phase is one commit
on the `phase11-14` branch, and `make test` checks all of it: **62 steps pass**
in a headless QEMU run with 2 CPUs.

| Phase | Commit | What it adds |
|---|---|---|
| 11 | `c453b40` | Lazy memory, copy-on-write `fork`, file-backed `mmap` |
| 12 | `7684696` | Signals, Ctrl-C/Ctrl-Z, job control |
| 13 | `76e72f1` | Processes on every CPU, FPU/SSE context switching |
| 14 | `986aa7a` | TCP, sockets |

## Phase 11: Virtual memory done properly

**Before:** every process got a 1 MiB stack and its whole heap up front, and
`fork` copied all of the parent's memory.

**Now:**
- **Lazy memory.** The stack (now up to 8 MiB), the `brk` heap and every `mmap`
  region are recorded as address ranges. Pages are allocated the first time
  they are touched: the page-fault handler resolves the fault and retries the
  instruction. Shrinking the heap frees its pages.
- **Copy-on-write `fork`.** User frames are reference counted. `fork` copies
  only page tables and marks every page read-only with a software COW bit
  (PTE bit 9). The first write gets a private copy, or simply becomes writable
  again if the process is the last user of the frame.
- **File-backed `mmap`.** `mmap` takes the Linux six-argument ABI. File
  mappings are private copies whose pages are read from the file on first
  touch. `munmap` is new.
- **No page faults under locks.** Syscalls fault in user buffers before taking
  any lock. A page fault while the kernel holds a lock was the deadlock risk
  noted in Phase 10.

`memtest` checks it:

| Check | Result |
|---|---|
| Reserving 64 MiB | under 8 frames |
| Touching 256 pages | about 256 frames |
| `fork` of a 4 MiB working set | under 64 frames, not 1024 |
| Child writes after `fork` | the parent's data is unchanged |
| File mapping of the 1.5 MB `big.txt` | 15,000 lines, also correct at an offset |
| Writing to a private mapping | does not reach the file |
| Recursion using 3 MiB of stack | works |
| Touching memory after `munmap` | the process gets SIGSEGV |

## Phase 12: Signals and job control

- **Signal state per process:** pending and blocked bitmasks, a handler for
  each signal, a process group, and a new `Stopped` state.
- **Delivery when returning to user mode.** Signals are delivered at the end of
  every syscall. A hook in the timer and yield stubs also covers programs that
  never make syscalls.
- **Handlers.** A handler runs on the user stack with a saved frame (all
  registers, the FPU state and the old mask). It returns through
  `rt_sigreturn`, which restores everything through `iretq`: `sysret` would
  lose `rcx` and `r11`.
- **Default actions:** terminate, stop or ignore. SIGKILL and SIGSTOP cannot be
  caught. SIGCONT resumes a stopped process, a parent gets SIGCHLD when its
  child stops or exits, and writing to a pipe or socket nobody reads raises
  SIGPIPE.
- **Interrupted waits.** Blocking calls (`wait`, pipes, console reads, sockets)
  return EINTR when a signal arrives.
- **New and extended syscalls:** `wait4` with `WUNTRACED` and process-group
  selectors, `kill` for whole groups, `setpgid`/`getpgid`,
  `tcsetpgrp`/`tcgetpgrp`.
- **Ctrl-C / Ctrl-Z.** The boot CPU's timer tick reads console input whenever a
  process group owns the console. Ctrl-C and Ctrl-Z therefore reach a
  foreground job even if it never reads input.
- **Job control in the shell.** Each command line is its own process group,
  and the foreground job owns the console. The new builtins are `jobs`, `fg`,
  `bg` and `kill %n`. The shell and `init` ignore terminal signals.

Bugs found along the way:
- **32-bit PIDs.** `waitpid(-pgid)` passes a C `int`, so the upper half of the
  register is not sign-extended. The kernel read it as a huge positive PID.
  PID arguments are now treated as 32-bit.
- **Invisible compiler errors.** The pinned nightly rustc crashes (an ICE) while
  rendering some full error messages. That crash is what produced the 47
  `rustc-ice-*.txt` files that used to be in the repository. The kernel build
  now uses `--message-format=short`, so the real error is always shown.

`sigtest` covers the following:
- a handler runs, and registers and FPU state survive it
- delivery to a pure CPU loop through the timer path
- SIGTERM's default action, and SIG_IGN
- EINTR on a blocked `read`
- SIGSTOP and SIGCONT seen through `WUNTRACED`
- SIGPIPE
- signalling a whole process group
- SIGCHLD

The suite also presses Ctrl-C and Ctrl-Z on a running `spin`, then checks
`jobs`, `bg`, `fg` and `kill %1`.

## Phase 13: Every CPU runs processes

- **Timers on every CPU.** The Application Processors now start their own LAPIC
  timer and enable SSE, so their ticks schedule processes too. Timekeeping and
  the console pump stay on the boot CPU.
- **FPU/SSE context switching.** Each process has an FXSAVE area: `schedule()`
  saves and restores it, `fork` copies it and `exec` resets it. Before this,
  two processes using SSE could corrupt each other's registers, even on one
  CPU.
- **Locks that could deadlock a CPU.** The frame allocator and the keyboard
  decoder were locked with interrupts on in places. Page faults and syscalls
  take those locks with interrupts off, so a holder preempted on the same CPU
  could hang it. Both now always disable interrupts while held.
- **One filesystem lock.** ext2 updates its metadata in several steps, so all
  VFS operations are now serialized by one lock.
- **New tools:** the `getcpu` syscall, and `ps` shows each process's CPU.

`smptest` runs four CPU-bound workers. Each one checks its own SSE rounding
mode, a tag kept in `xmm15`, and floating-point sums it knows the exact answer
to. As a negative control I disabled the FPU save/restore: the test failed with
about 31,000 errors, and it passes with 0 errors when switching is on. All the
other tests now run with processes spread over both CPUs.

## Phase 14: TCP and sockets

**Fixes to the network driver and lower layers:**
- **TX buffers.** All four transmit descriptors used to share one DMA buffer,
  so back-to-back sends overwrote packets still in flight. Each descriptor now
  has its own buffer, the driver waits until the card releases a descriptor
  before reusing it, and sends are locked.
- **ARP and IPv4.** ARP now answers requests, keeps a cache and learns from
  incoming packets. IPv4 input is enabled. Addresses under `127.0.0.0/8` and
  our own address go through a loopback queue.

**TCP** (`net/tcp.rs`):
- active and passive open
- in-order data transfer with window flow control and the MSS option
- retransmission with exponential backoff, plus zero-window probes
- graceful close in every state, RST, and TIME-WAIT

Segments are processed in the NIC interrupt, and timeouts run on the boot
CPU's timer.

**Sockets are file descriptors,** so `read`, `write`, `close`, `dup2` and
`fork` work on them unchanged. The calls `socket`, `bind`, `listen`, `accept`
and `connect` use custom numbers 410–414, because Linux's numbers collide
with `getticks`. libc gains `sys/socket.h`, `netinet/in.h` and `arpa/inet.h`.

**Tested over the real NIC and QEMU's user networking:**
- `tcptest`: a 256 KiB echo over loopback, checked byte for byte, plus a
  refused connection and a clean close
- the host fetches 1.5 MB from the guest's `tcpserve` through a forwarded port
  (host 5555 → guest 8080), and every byte matches
- `tcpget` in the guest downloads 300,000 bytes from a server on the host, with
  a matching checksum

## Known limitations

- **DOOM is still not re-tested.** The doomgeneric port sources are not in the
  repository.
- **TCP is deliberately simple.** It does no out-of-order reassembly (such
  segments are dropped and re-acknowledged), no SACK, no window scaling and
  no Nagle. There is no UDP socket API, and no IPv6.
- **Sockets are TCP only.** There are no non-blocking sockets and no
  `select`/`poll`.
- **Signals are minimal.** There is no `sigprocmask` or `sigaction` flags
  (`signal()` keeps BSD semantics), and no SIGTTOU. Background readers of the
  console wait until they are in the foreground instead of being stopped.
- **One global filesystem lock.** It is simple and safe, but filesystem
  operations do not run in parallel.
- **Writable files are buffered whole.** Files opened for writing are still
  kept in memory until they are closed.
