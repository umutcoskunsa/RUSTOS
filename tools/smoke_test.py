#!/usr/bin/env python3
"""Headless boot test for MYNEWOS.

Boots the OS in QEMU with the serial port on stdio, types commands into the
shell over serial (the shell reads COM1 as well as the keyboard) and checks the
output for expected patterns.

Usage:
    tools/smoke_test.py                      # run the default suite
    tools/smoke_test.py "ps" "run hello.elf" # run ad-hoc commands, print output

Each step waits for a regex in the serial output that appears *after* the
command was sent. A step without a command checks the output since the
previous command instead. Commands "^C" and "^Z" type the control character
alone. The full serial log is written to build/serial.log.
"""
import os
import re
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BUILD = os.path.join(ROOT, "build")

QEMU = [
    "qemu-system-x86_64",
    "-fda", os.path.join(BUILD, "main_floppy.img"),
    "-hda", os.path.join(BUILD, "disk.img"),
    "-hdb", os.path.join(BUILD, "data.img"),
    "-smp", "2", "-m", "256M", "-boot", "order=a",
    "-netdev", "user,id=net0", "-device", "rtl8139,netdev=net0",
    "-vga", "std", "-display", "none", "-monitor", "none",
    "-serial", "stdio", "-no-reboot",
]

# A shell is ready for input: kernel console "> " or user shell "<cwd>$ "
PROMPT = r"(> |\$ )$"

# (command, regex expected after it, timeout seconds)
DEFAULT_SUITE = [
    # Boot goes init (PID 1) -> user shell in Ring 3
    (None, r"MYNEWOS user shell", 60),
    ("ls", r"HELLO\.ELF", 10),
    ("cat hello.txt", r"Hello from MYNEWOS FAT32 disk!", 10),
    ("echo hi   there", r"\nhi there\r?\n", 10),
    ("ls /data", r"readme\.txt", 10),
    ("cd /data", r"/data\$ $", 10),
    ("cat readme.txt", r"This is a second file to test directory listing\.", 10),
    ("pwd", r"\n/data\r?\n", 10),
    ("cd /", r"\n/\$ $", 10),
    ("hello_c", r"Free works too!", 20),
    ("iotest", r"Read 15 bytes from offset 10: ' the Shell\. Typ'", 20),
    ("parent", r"PARENT: Received message: Hello from the Child Process!", 30),
    ("waittest", r"WAITTEST: PASS", 30),
    ("forktest", r"FORKTEST: PASS", 30),
    ("memtest", r"MEMTEST: PASS", 60),
    ("sigtest", r"SIGTEST: PASS", 60),
    ("smptest", r"SMPTEST: PASS", 60),
    # Job control: Ctrl-C reaches a foreground job that never makes syscalls
    ("spin", r"spin: running", 10),
    ("^C", r"\n/\$ $", 10),
    ("echo after ctrl-c", r"\nafter ctrl-c", 10),
    # Ctrl-Z stops it; bg/fg resume it
    ("spin", r"spin: running", 10),
    ("^Z", r"\[1\]\+ Stopped  spin", 10),
    ("jobs", r"\[1\]  Stopped  spin", 10),
    ("bg", r"\[1\] spin &", 10),
    ("jobs", r"\[1\]  Running  spin", 10),
    ("fg", r"\nspin\r?\n", 10),
    ("^C", r"\n/\$ $", 10),
    ("spin &", r"\[1\] \d+", 10),
    ("kill %1", r"/\$ ", 10),
    ("echo sync", r"\nsync", 10),
    (None, r"\[1\]  Done +spin &", 10),
    ("ls | cat", r"WAITTEST\.ELF", 15),
    ("echo saved to fat32 > out.txt", PROMPT, 15),
    ("cat out.txt", r"saved to fat32", 10),
    ("echo saved to ext2 > /data/note.txt", PROMPT, 15),
    ("cat /data/note.txt", r"saved to ext2", 10),
    ("wc big.txt", r"15000 1500000 big\.txt", 30),
    ("crash", r"killed by signal 11", 15),
    ("nosuchcmd", r"nosuchcmd: command not found", 10),
    ("whoami", r"uid=0 gid=0", 10),
    # Leaving the user shell ends init; the kernel console takes over
    ("exit", r"init exited; this is the kernel console", 20),
    ("free", r"Frames: \d+ used / \d+ total", 10),
    # Spawn/exit many processes; every frame must come back
    ("stress hello.elf 40", r"STRESS: 40 runs, frames before=(\d+) after=\1 \(no leak\)", 120),
    ("stress forktest.elf 5", r"STRESS: 5 runs, frames before=(\d+) after=\1 \(no leak\)", 120),
    ("stress crash.elf 5", r"STRESS: 5 runs, frames before=(\d+) after=\1 \(no leak\)", 60),
    ("stress memtest.elf 3", r"STRESS: 3 runs, frames before=(\d+) after=\1 \(no leak\)", 120),
    ("stress sigtest.elf 3", r"STRESS: 3 runs, frames before=(\d+) after=\1 \(no leak\)", 120),
    ("stress smptest.elf 2", r"STRESS: 2 runs, frames before=(\d+) after=\1 \(no leak\)", 120),
    ("ps", r"PID  \| PPID", 10),
    # Credentials are per process and inherited: a non-root shell cannot
    # overwrite root's 0644 file on ext2
    ("su 1000", r"Switched to UID 1000", 10),
    ("sh", r"MYNEWOS user shell", 20),
    ("whoami", r"uid=1000 gid=0", 10),
    ("echo overwrite > /data/note.txt", r"sh: cannot write /data/note.txt", 10),
    ("cat /data/note.txt", r"saved to ext2", 10),
    ("exit", r"\n> $", 20),
    ("su 0", r"Switched to UID 0", 10),
]


CONTROL = {"^C": b"\x03", "^Z": b"\x1a"}


class Serial:
    def __init__(self, proc):
        self.proc = proc
        self.buf = ""
        self.lock = threading.Lock()
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        while True:
            chunk = self.proc.stdout.read1(4096) if hasattr(self.proc.stdout, "read1") else self.proc.stdout.read(1)
            if not chunk:
                break
            with self.lock:
                self.buf += chunk.decode("latin-1")

    def mark(self):
        with self.lock:
            return len(self.buf)

    def wait_for(self, pattern, start, timeout):
        deadline = time.time() + timeout
        rx = re.compile(pattern)
        while time.time() < deadline:
            with self.lock:
                m = rx.search(self.buf, start)
            if m:
                return m
            if self.proc.poll() is not None:
                return None
            time.sleep(0.1)
        return None

    def send(self, line):
        if line in CONTROL:
            self.proc.stdin.write(CONTROL[line])
            self.proc.stdin.flush()
            return
        # The shell maps CR to newline; type slowly so the 16550 FIFO never overflows
        for ch in line + "\r":
            self.proc.stdin.write(ch.encode())
            self.proc.stdin.flush()
            time.sleep(0.01)


def main():
    adhoc = sys.argv[1:]
    steps = DEFAULT_SUITE if not adhoc else [(None, PROMPT, 60)] + [
        (c, PROMPT, 30) for c in adhoc
    ]

    proc = subprocess.Popen(QEMU, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    ser = Serial(proc)
    passed = 0
    failures = 0
    last_start = 0
    try:
        for i, (cmd, expect, timeout) in enumerate(steps):
            start = ser.mark()
            if cmd is not None:
                # Wait until the shell is idle at a prompt before typing
                # (a control character goes to the running foreground job)
                if cmd not in CONTROL:
                    ser.wait_for(PROMPT, max(0, start - 16), 5)
                start = ser.mark()
                ser.send(cmd)
                last_start = start
            elif i > 0:
                start = last_start  # check the previous command's output
            m = ser.wait_for(expect, start, timeout)
            label = cmd if cmd is not None else ("<boot>" if i == 0 else "  (same output)")
            if m:
                passed += 1
                print(f"PASS  {label:28} -> {m.group(0)!r}")
            else:
                failures += 1
                print(f"FAIL  {label:28} (expected /{expect}/ within {timeout}s)")
                if proc.poll() is not None:
                    print("QEMU exited early")
                    break
            time.sleep(0.3)
        time.sleep(0.5)
    finally:
        proc.kill()
        proc.wait()
        with open(os.path.join(BUILD, "serial.log"), "w", encoding="latin-1") as f:
            f.write(ser.buf)

    print(f"\n{passed}/{len(steps)} steps passed. Full log: build/serial.log")
    return 0 if passed == len(steps) else 1


if __name__ == "__main__":
    sys.exit(main())
