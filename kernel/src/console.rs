/// Console input: decodes the PS/2 keyboard queue and the COM1 serial port into
/// characters, and provides a line-buffered stdin for user processes.
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;

/// Try to pop one decoded character from the keyboard scancode queue or the serial port.
pub fn poll_char() -> Option<char> {
    use pc_keyboard::{layouts, DecodedKey, HandleControl, Keyboard, ScancodeSet1};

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
    lazy_static! {
        static ref KB: Mutex<Keyboard<layouts::Us104Key, ScancodeSet1>> = Mutex::new(
            Keyboard::new(ScancodeSet1::new(), layouts::Us104Key, HandleControl::Ignore)
        );
    }

    let queue = crate::task::keyboard::SCANCODE_QUEUE.try_get().ok()?;
    let scancode = queue.pop()?;
    let mut kb = KB.lock();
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

/// Move pending keystrokes into the line buffer, echoing them. Returns true
/// once there is something for a reader (a full line or EOF).
fn pump(ld: &mut LineDiscipline) -> bool {
    while let Some(c) = poll_char() {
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
            c => {
                let mut utf8 = [0u8; 4];
                ld.editing.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
                crate::print!("{}", c);
            }
        }
    }
    !ld.ready.is_empty() || ld.eof
}

/// read() on the console: blocks until a full line (or EOF) is available.
/// Called from a syscall, so interrupts are off; they are enabled only while
/// halting between polls, when no locks are held.
pub fn read_stdin(buf: &mut [u8]) -> usize {
    loop {
        {
            let mut ld = STDIN.lock();
            if pump(&mut ld) {
                if ld.ready.is_empty() {
                    ld.eof = false;
                    return 0;
                }
                let n = core::cmp::min(buf.len(), ld.ready.len());
                for (i, b) in ld.ready.drain(..n).enumerate() {
                    buf[i] = b;
                }
                return n;
            }
        }
        // Let the keyboard/timer interrupts in (the timer may run other processes)
        x86_64::instructions::interrupts::enable_and_hlt();
        x86_64::instructions::interrupts::disable();
    }
}
