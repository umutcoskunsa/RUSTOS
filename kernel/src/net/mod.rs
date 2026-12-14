pub mod rtl8139;
pub mod ethernet;
pub mod arp;
pub mod ipv4;
pub mod udp;
pub mod tcp;
pub mod socket;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

/// QEMU user networking (slirp) defaults
pub const OUR_IP: [u8; 4] = [10, 0, 2, 15];
pub const OUR_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
pub const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
pub const LOOPBACK_IP: [u8; 4] = [127, 0, 0, 1];

pub fn init() {
    crate::serial_println!("NET: Initializing Network Stack...");
    rtl8139::init();
    // Learn the gateway's MAC early so the first connection does not wait for ARP
    arp::send_request(GATEWAY_IP);
}

/// Addresses that never leave the machine.
pub fn is_local(ip: [u8; 4]) -> bool {
    ip == OUR_IP || ip[0] == 127
}

/// IP packets sent to ourselves. They are queued instead of being handled
/// immediately because the sender usually holds the TCP lock.
static LOOPBACK: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static DRAINING: AtomicBool = AtomicBool::new(false);

pub fn queue_loopback(packet: Vec<u8>) {
    x86_64::instructions::interrupts::without_interrupts(|| LOOPBACK.lock().push_back(packet));
}

/// Deliver queued loopback packets. Called after network operations release
/// their locks (syscalls, timer tick); re-entrant calls return immediately.
pub fn process_loopback() {
    if DRAINING.swap(true, Ordering::Acquire) {
        return;
    }
    loop {
        let packet = x86_64::instructions::interrupts::without_interrupts(|| LOOPBACK.lock().pop_front());
        match packet {
            Some(p) => ipv4::handle_packet(&p),
            None => break,
        }
    }
    DRAINING.store(false, Ordering::Release);
}

/// Boot CPU timer tick: TCP retransmissions and timeouts.
pub fn tick() {
    tcp::tick();
    process_loopback();
}
