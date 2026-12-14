/// Console input: decodes the PS/2 keyboard queue and the COM1 serial port into
/// characters, and provides a line-buffered stdin for user processes.
///
/// While a process group owns the console (the foreground group, set with
/// tcsetpgrp or by the kernel console when it runs a program), the timer tick
/// pumps input continuously so Ctrl-C / Ctrl-Z reach the foreground group even
/// when nobody is reading.
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use spin::Mutex;
use lazy_static::lazy_static;

/// Process group that receives terminal signals; 0 = the kernel console reads input
static FOREGROUND: AtomicUsize = AtomicUsize::new(0);
/// Set by Ctrl-C / Ctrl-Z: the line being edited is thrown away
static DISCARD_LINE: AtomicBool = AtomicBool::new(false);

pub fn set_foreground(pgid: usize) {
    FOREGROUND.store(pgid, Ordering::SeqCst);
}

pub fn foreground() -> usize {
    FOREGROUND.load(Ordering::SeqCst)
}

lazy_static! {
    static ref KB: Mutex<pc_keyboard::Keyboard<pc_keyboard::layouts::Us104Key, pc_keyboard::ScancodeSet1>> =
        Mutex::new(pc_keyboard::Keyboard::new(
            pc_keyboard::ScancodeSet1::new(),
            pc_keyboard::layouts::Us104Key,
            // Ctrl+letter produces control characters (Ctrl-C = 0x03)
            pc_keyboard::HandleControl::MapLettersToUnicode,
        ));

    /// Characters collected by the timer pump, waiting for a reader
    static ref PUMPED: Mutex<VecDeque<char>> = Mutex::new(VecDeque::new());
}

/// Try to pop one decoded character from the keyboard scancode queue or the serial port.
pub fn poll_char() -> Option<char> {
    poll(true)
}

/// `blocking` = false is for interrupt context: give up if the keyboard
/// decoder is busy instead of spinning on it.
fn poll(blocking: bool) -> Option<char> {
    use pc_keyboard::DecodedKey;

    // --- 1. Check Serial Port (so user can type in the terminal directly) ---
    {
        // To read from COM1: port 0x3F8 offsets. Line Status Register is +5.
        let status = unsafe { x86_64::instructions::port::PortReadOnly::<u8>::new(0x3F8 + 5).read() };
        if (status & 1) != 0 {
            // Data Ready! Read it from 0x3F8.
            let data = unsafe { x86_64::instructions::port::PortReadOnly::<u8>::new(0x3F8).read() };
            return match data {
                0x7F | 0x08 => Some('\x08'), // Backspace / Delete
                0x0D => Some('\n'),          // Carriage Return (Map to \n)
                0x0A => None,                // Ignore Line Feed (avoid double \n)
                c    => Some(c as char),     // Standard ASCII
            };
        }
    }

    // --- 2. Check PS/2 Keyboard Scancode Queue ---
    // Interrupts off while the decoder is locked: the timer pump also uses it
    x86_64::instructions::interrupts::without_interrupts(|| {
        let queue = crate::task::keyboard::SCANCODE_QUEUE.try_get().ok()?;
        let mut kb = if blocking { KB.lock() } else { KB.try_lock()? };
        let scancode = queue.pop()?;
        if let Ok(Some(event)) = kb.add_byte(scancode) {
            if let Some(key) = kb.process_keyevent(event) {
                match key {
                    DecodedKey::Unicode(c) => return Some(c),
                    // Map Delete and Backspace raw keys to \x08
                    DecodedKey::RawKey(pc_keyboard::KeyCode::Backspace) => return Some('\x08'),
                    DecodedKey::RawKey(pc_keyboard::KeyCode::Delete)    => return Some('\x08'),
                    DecodedKey::RawKey(_) => {}
                }
            }
        }
        None
    })
}

/// Ctrl-C / Ctrl-Z / Ctrl-\ send a signal to the foreground process group.
/// Returns true if `c` was such a character.
fn terminal_signal(c: char) -> bool {
    let sig = match c {
        '\x03' => crate::signal::SIGINT,
        '\x1a' => crate::signal::SIGTSTP,
        '\x1c' => 3, // SIGQUIT
        _ => return false,
    };
    let fg = foreground();
    if fg != 0 {
        DISCARD_LINE.store(true, Ordering::SeqCst);
        let _ = crate::signal::send(-(fg as i64), sig, crate::fs::Creds::ROOT);
    }
    true
}

/// Timer tick (boot CPU): move pending input into the pump buffer and act on
/// terminal signal characters. Only active while a process group owns the
/// console; otherwise the kernel console reads input itself.
pub fn pump() {
    if foreground() == 0 {
        return;
    }
    while let Some(c) = poll(false) {
        if !terminal_signal(c) {
            PUMPED.lock().push_back(c);
        }
    }
}

struct LineDiscipline {
    /// The line being edited (echoed, not yet visible to readers)
    editing: Vec<u8>,
    /// Completed input waiting to be read
    ready: VecDeque<u8>,
    /// Ctrl-D on an empty line: the next read returns 0 (end of file)
    eof: bool,
}

lazy_static! {
    static ref STDIN: Mutex<LineDiscipline> =
        Mutex::new(LineDiscipline { editing: Vec::new(), ready: VecDeque::new(), eof: false });
}

fn edit(ld: &mut LineDiscipline, c: char) {
    match c {
        '\n' => {
            crate::println!("");
            ld.editing.push(b'\n');
            ld.ready.extend(ld.editing.drain(..));
        }
        '\x08' => {
            if ld.editing.pop().is_some() {
                crate::print!("\x08");
            }
        }
        '\x04' => {
            // Ctrl-D: flush the partial line, or signal EOF on an empty one
            if ld.editing.is_empty() {
                ld.eof = true;
            } else {
                ld.ready.extend(ld.editing.drain(..));
            }
        }
        c if terminal_signal(c) => {}
        c => {
            let mut utf8 = [0u8; 4];
            ld.editing.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
            crate::print!("{}", c);
        }
    }
}

/// Move pending keystrokes into the line buffer, echoing them. Returns true
/// once there is something for a reader (a full line or EOF).
fn pump_line(ld: &mut LineDiscipline) -> bool {
    loop {
        let pumped = PUMPED.lock().pop_front();
        match pumped.or_else(poll_char) {
            Some(c) => edit(ld, c),
            None => break,
        }
    }
    if DISCARD_LINE.swap(false, Ordering::SeqCst) && !ld.editing.is_empty() {
        ld.editing.clear();
        crate::println!("^C");
    }
    !ld.ready.is_empty() || ld.eof
}

/// read() on the console: blocks until a full line (or EOF) is available.
/// Returns None if a signal interrupted the wait (EINTR). Processes outside the
/// foreground group wait until their group is in the foreground.
/// Called from a syscall, so interrupts are off; they are enabled only while
/// halting between polls, when no locks are held.
pub fn read_stdin(buf: &mut [u8]) -> Option<usize> {
    let me = crate::process::current_pid();
    loop {
        if crate::signal::interrupted() {
            return None;
        }
        let fg = foreground();
        let in_foreground = fg == 0 || x86_64::instructions::interrupts::without_interrupts(|| {
            crate::process::PROCESS_TABLE.lock().iter().any(|p| p.pid == me && p.pgid == fg)
        });
        if in_foreground {
            let mut ld = STDIN.lock();
            if pump_line(&mut ld) {
                if ld.ready.is_empty() {
                    ld.eof = false;
                    return Some(0);
                }
                let n = core::cmp::min(buf.len(), ld.ready.len());
                for (i, b) in ld.ready.drain(..n).enumerate() {
                    buf[i] = b;
                }
                return Some(n);
            }
        }
        // Let the keyboard/timer interrupts in (the timer may run other processes)
        x86_64::instructions::interrupts::enable_and_hlt();
        x86_64::instructions::interrupts::disable();
    }
}
