/// TCP (RFC 793 subset).
///
/// All connections live in one table behind one lock. Incoming segments are
/// processed in the NIC interrupt (or from the loopback queue); the boot CPU's
/// timer drives retransmission and TIME-WAIT expiry; sockets (net/socket.rs)
/// call in from syscalls. Whenever something a blocked process may wait for
/// changes, `wake` is set and blocked processes are woken after the lock is
/// released.
///
/// Supported: active and passive open, in-order data transfer with window flow
/// control, retransmission of the oldest unacknowledged segment with
/// exponential backoff, graceful close in all states, RST. Not supported:
/// out-of-order reassembly (out-of-order segments are dropped and re-ACKed),
/// SACK, window scaling, Nagle, urgent data.
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;
use super::ipv4;

const MSS: usize = 1460;
const RECV_CAP: usize = 32 * 1024;
const SEND_CAP: usize = 64 * 1024;
const MAX_IN_FLIGHT: usize = 16 * MSS;
const RTO_TICKS: u64 = 20;
const MAX_RETRIES: u32 = 10;
const TIME_WAIT_TICKS: u64 = 100;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
    Closed,
}

struct Tcb {
    state: State,
    local_ip: [u8; 4],
    local_port: u16,
    remote_ip: [u8; 4],
    remote_port: u16,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    rcv_nxt: u32,
    /// Bytes from snd_una on: sent-but-unacknowledged, then not yet sent
    send_buf: VecDeque<u8>,
    recv_buf: VecDeque<u8>,
    fin_queued: bool,
    fin_sent: bool,
    peer_fin: bool,
    reset: bool,
    rto_at: Option<u64>,
    retries: u32,
    time_wait_until: u64,
    /// Listening port of a passively opened connection not yet accepted
    listener: Option<u16>,
    /// No socket refers to this connection any more
    orphan: bool,
}

struct Listener {
    backlog: VecDeque<usize>,
    max: usize,
}

struct Tcp {
    tcbs: BTreeMap<usize, Tcb>,
    listeners: BTreeMap<u16, Listener>,
    next_id: usize,
    next_port: u16,
    wake: bool,
}

static TCP: Mutex<Tcp> = Mutex::new(Tcp {
    tcbs: BTreeMap::new(),
    listeners: BTreeMap::new(),
    next_id: 1,
    next_port: 49152,
    wake: false,
});

fn now() -> u64 {
    crate::interrupts::TICK_COUNT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Sequence number comparisons modulo 2^32
fn seq_lt(a: u32, b: u32) -> bool { (a.wrapping_sub(b) as i32) < 0 }
fn seq_le(a: u32, b: u32) -> bool { (a.wrapping_sub(b) as i32) <= 0 }

/// Run `f` on the connection table; afterwards wake blocked processes if
/// anything changed. Loopback packets produced meanwhile are delivered by the
/// caller (process_loopback) once no lock is held.
fn with_tcp<R>(f: impl FnOnce(&mut Tcp) -> R) -> R {
    let (result, wake) = without_interrupts(|| {
        let mut tcp = TCP.lock();
        let result = f(&mut tcp);
        (result, core::mem::take(&mut tcp.wake))
    });
    if wake {
        crate::process::wake_blocked();
    }
    result
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

fn segment_checksum(src: [u8; 4], dst: [u8; 4], segment: &[u8]) -> u16 {
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src);
    pseudo[4..8].copy_from_slice(&dst);
    pseudo[9] = ipv4::PROTO_TCP;
    pseudo[10..12].copy_from_slice(&(segment.len() as u16).to_be_bytes());
    ipv4::checksum_finish(ipv4::checksum_add(ipv4::checksum_add(0, &pseudo), segment))
}

fn send_raw(src: [u8; 4], dst: [u8; 4], sport: u16, dport: u16, seq: u32, ack: u32, flags: u8, window: u16, data: &[u8]) {
    let header_len = if flags & SYN != 0 { 24 } else { 20 };
    let mut seg = alloc::vec![0u8; header_len + data.len()];
    seg[0..2].copy_from_slice(&sport.to_be_bytes());
    seg[2..4].copy_from_slice(&dport.to_be_bytes());
    seg[4..8].copy_from_slice(&seq.to_be_bytes());
    seg[8..12].copy_from_slice(&ack.to_be_bytes());
    seg[12] = ((header_len / 4) as u8) << 4;
    seg[13] = flags;
    seg[14..16].copy_from_slice(&window.to_be_bytes());
    if flags & SYN != 0 {
        // MSS option
        seg[20] = 2;
        seg[21] = 4;
        seg[22..24].copy_from_slice(&(MSS as u16).to_be_bytes());
    }
    seg[header_len..].copy_from_slice(data);
    let sum = segment_checksum(src, dst, &seg);
    seg[16..18].copy_from_slice(&sum.to_be_bytes());
    ipv4::send(src, dst, ipv4::PROTO_TCP, &seg);
}

fn emit(t: &Tcb, flags: u8, seq: u32, data: &[u8]) {
    let window = core::cmp::min(RECV_CAP - t.recv_buf.len(), 0xFFFF) as u16;
    let ack = if flags & ACK != 0 { t.rcv_nxt } else { 0 };
    send_raw(t.local_ip, t.remote_ip, t.local_port, t.remote_port, seq, ack, flags, window, data);
}

fn send_ack(t: &Tcb) {
    emit(t, ACK, t.snd_nxt, &[]);
}

/// Bytes of send_buf already sent (in flight)
fn sent_data(t: &Tcb) -> usize {
    let in_flight = t.snd_nxt.wrapping_sub(t.snd_una) as usize;
    in_flight - (t.fin_sent && t.snd_nxt != t.snd_una) as usize
}

fn arm_rto(t: &mut Tcb) {
    if t.rto_at.is_none() {
        t.rto_at = Some(now() + RTO_TICKS);
    }
}

/// Send whatever the window allows, then the FIN once all data is out.
fn output(t: &mut Tcb) {
    if !matches!(t.state, State::Established | State::CloseWait) {
        return;
    }
    loop {
        let sent = sent_data(t);
        let unsent = t.send_buf.len() - sent;
        let in_flight = t.snd_nxt.wrapping_sub(t.snd_una) as usize;
        let window = core::cmp::min(t.snd_wnd as usize, MAX_IN_FLIGHT);
        if unsent > 0 && in_flight < window {
            let n = core::cmp::min(core::cmp::min(unsent, MSS), window - in_flight);
            let chunk: Vec<u8> = t.send_buf.range(sent..sent + n).copied().collect();
            emit(t, ACK | PSH, t.snd_nxt, &chunk);
            t.snd_nxt = t.snd_nxt.wrapping_add(n as u32);
            arm_rto(t);
            continue;
        }
        if unsent == 0 && t.fin_queued && !t.fin_sent {
            emit(t, FIN | ACK, t.snd_nxt, &[]);
            t.snd_nxt = t.snd_nxt.wrapping_add(1);
            t.fin_sent = true;
            t.state = if t.state == State::Established { State::FinWait1 } else { State::LastAck };
            arm_rto(t);
        }
        if unsent > 0 && t.snd_wnd == 0 {
            arm_rto(t); // zero window: the timer sends probes
        }
        return;
    }
}

/// Retransmission timeout: resend the oldest unacknowledged thing.
fn retransmit(t: &mut Tcb) {
    t.retries += 1;
    if t.retries > MAX_RETRIES {
        t.reset = true;
        t.state = State::Closed;
        t.rto_at = None;
        return;
    }
    match t.state {
        State::SynSent => emit(t, SYN, t.iss, &[]),
        State::SynReceived => emit(t, SYN | ACK, t.iss, &[]),
        _ => {
            let unacked_data = core::cmp::min(sent_data(t), t.send_buf.len());
            if unacked_data > 0 {
                let n = core::cmp::min(unacked_data, MSS);
                let chunk: Vec<u8> = t.send_buf.range(..n).copied().collect();
                emit(t, ACK | PSH, t.snd_una, &chunk);
            } else if t.fin_sent && t.snd_una != t.snd_nxt {
                emit(t, FIN | ACK, t.snd_nxt.wrapping_sub(1), &[]);
            } else if t.send_buf.len() > sent_data(t) && t.snd_wnd == 0 {
                // Zero-window probe: one byte beyond the window
                let byte = [t.send_buf[sent_data(t)]];
                emit(t, ACK, t.snd_nxt, &byte);
                t.snd_nxt = t.snd_nxt.wrapping_add(1);
            } else {
                t.rto_at = None;
                return;
            }
        }
    }
    t.rto_at = Some(now() + (RTO_TICKS << core::cmp::min(t.retries, 5)));
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

/// Handle a TCP segment from `src` to `dst` (one of our addresses).
pub fn input(src: [u8; 4], dst: [u8; 4], seg: &[u8]) {
    if seg.len() < 20 || segment_checksum(src, dst, seg) != 0 {
        return;
    }
    let sport = u16::from_be_bytes([seg[0], seg[1]]);
    let dport = u16::from_be_bytes([seg[2], seg[3]]);
    let seq = u32::from_be_bytes(seg[4..8].try_into().unwrap());
    let ack = u32::from_be_bytes(seg[8..12].try_into().unwrap());
    let header_len = ((seg[12] >> 4) as usize) * 4;
    let flags = seg[13];
    let window = u16::from_be_bytes([seg[14], seg[15]]) as u32;
    if header_len < 20 || header_len > seg.len() {
        return;
    }
    let payload = &seg[header_len..];

    with_tcp(|tcp| {
        let found = tcp.tcbs.iter().find(|(_, t)| {
            t.local_port == dport && t.remote_port == sport && t.remote_ip == src && t.state != State::Closed
        }).map(|(id, _)| *id);

        let Some(id) = found else {
            // New connection for a listening socket?
            if flags & SYN != 0 && flags & ACK == 0 && flags & RST == 0 {
                if let Some(l) = tcp.listeners.get(&dport) {
                    let pending = tcp.tcbs.values().filter(|t| t.listener == Some(dport)).count();
                    if pending < l.max {
                        let iss = initial_seq(dport, sport);
                        let t = Tcb {
                            state: State::SynReceived,
                            local_ip: dst, local_port: dport, remote_ip: src, remote_port: sport,
                            iss, snd_una: iss, snd_nxt: iss.wrapping_add(1), snd_wnd: window,
                            rcv_nxt: seq.wrapping_add(1),
                            send_buf: VecDeque::new(), recv_buf: VecDeque::new(),
                            fin_queued: false, fin_sent: false, peer_fin: false, reset: false,
                            rto_at: Some(now() + RTO_TICKS), retries: 0, time_wait_until: 0,
                            listener: Some(dport), orphan: false,
                        };
                        emit(&t, SYN | ACK, iss, &[]);
                        let id = tcp.next_id;
                        tcp.next_id += 1;
                        tcp.tcbs.insert(id, t);
                    }
                    return; // backlog full: the client will retry the SYN
                }
            }
            // Nobody here: reset (never in reply to a reset)
            if flags & RST == 0 {
                if flags & ACK != 0 {
                    send_raw(dst, src, dport, sport, ack, 0, RST, 0, &[]);
                } else {
                    let len = payload.len() as u32 + (flags & SYN != 0) as u32 + (flags & FIN != 0) as u32;
                    send_raw(dst, src, dport, sport, 0, seq.wrapping_add(len), RST | ACK, 0, &[]);
                }
            }
            return;
        };

        let mut established_listener = None;
        {
            let t = tcp.tcbs.get_mut(&id).unwrap();
            if !segment(t, seq, ack, flags, window, payload) {
                return;
            }
            if t.state == State::Established && t.listener.is_some() && !t.orphan {
                established_listener = t.listener;
            }
        }
        tcp.wake = true;

        // A passive open completed: hand it to the listener's accept queue
        if let Some(port) = established_listener {
            let accepted = tcp.listeners.get_mut(&port).map(|l| {
                if !l.backlog.contains(&id) { l.backlog.push_back(id); }
            }).is_some();
            if !accepted {
                let t = tcp.tcbs.get_mut(&id).unwrap();
                emit(t, RST, t.snd_nxt, &[]);
                t.state = State::Closed;
                t.orphan = true;
            }
        }
        reap(tcp);
    });
}

/// Process a segment for an existing connection. Returns false if it was ignored.
fn segment(t: &mut Tcb, seq: u32, ack: u32, flags: u8, window: u32, payload: &[u8]) -> bool {
    if flags & RST != 0 {
        // Accept a reset only if it is plausibly for this connection
        if t.state == State::SynSent && !(flags & ACK != 0 && ack == t.snd_nxt) {
            return false;
        }
        t.reset = true;
        t.state = State::Closed;
        t.rto_at = None;
        return true;
    }

    match t.state {
        State::SynSent => {
            if flags & SYN != 0 && flags & ACK != 0 && ack == t.snd_nxt {
                t.rcv_nxt = seq.wrapping_add(1);
                t.snd_una = ack;
                t.snd_wnd = window;
                t.state = State::Established;
                t.rto_at = None;
                t.retries = 0;
                send_ack(t);
                output(t);
                return true;
            }
            return false;
        }
        State::SynReceived => {
            if flags & SYN != 0 && flags & ACK == 0 {
                emit(t, SYN | ACK, t.iss, &[]); // our SYN-ACK was lost
                return false;
            }
            if flags & ACK == 0 || ack != t.snd_nxt {
                return false;
            }
            t.snd_una = ack;
            t.snd_wnd = window;
            t.state = State::Established;
            t.rto_at = None;
            t.retries = 0;
            // fall through: the ACK may carry data
        }
        _ => {
            if flags & SYN != 0 {
                send_ack(t); // retransmitted SYN-ACK: our ACK was lost
                return false;
            }
        }
    }

    // Acknowledgements
    if flags & ACK != 0 {
        if seq_lt(t.snd_una, ack) && seq_le(ack, t.snd_nxt) {
            let acked = ack.wrapping_sub(t.snd_una) as usize;
            let fin_acked = t.fin_sent && ack == t.snd_nxt;
            let data_acked = core::cmp::min(acked - fin_acked as usize, t.send_buf.len());
            t.send_buf.drain(..data_acked);
            t.snd_una = ack;
            t.retries = 0;
            t.rto_at = if t.snd_una == t.snd_nxt { None } else { Some(now() + RTO_TICKS) };
            if fin_acked {
                match t.state {
                    State::FinWait1 => t.state = State::FinWait2,
                    State::Closing => {
                        t.state = State::TimeWait;
                        t.time_wait_until = now() + TIME_WAIT_TICKS;
                    }
                    State::LastAck => t.state = State::Closed,
                    _ => {}
                }
            }
        }
        if seq_le(t.snd_una, ack) {
            t.snd_wnd = window;
        }
    }

    // Data, in order only
    let mut need_ack = false;
    let accepts_data = matches!(t.state, State::Established | State::FinWait1 | State::FinWait2);
    let mut in_order = seq == t.rcv_nxt;
    if !payload.is_empty() {
        need_ack = true;
        if in_order && accepts_data {
            let n = core::cmp::min(RECV_CAP - t.recv_buf.len(), payload.len());
            t.recv_buf.extend(&payload[..n]);
            t.rcv_nxt = t.rcv_nxt.wrapping_add(n as u32);
            in_order = n == payload.len();
        }
    }

    // FIN (only once all data before it has been received)
    if flags & FIN != 0 && in_order && seq.wrapping_add(payload.len() as u32) == t.rcv_nxt && !t.peer_fin {
        t.rcv_nxt = t.rcv_nxt.wrapping_add(1);
        t.peer_fin = true;
        need_ack = true;
        match t.state {
            State::Established => t.state = State::CloseWait,
            State::FinWait1 => t.state = State::Closing,
            State::FinWait2 => {
                t.state = State::TimeWait;
                t.time_wait_until = now() + TIME_WAIT_TICKS;
            }
            _ => {}
        }
    }

    if need_ack {
        send_ack(t);
    }
    output(t);
    true
}

/// Drop connections that are finished and that no socket refers to.
fn reap(tcp: &mut Tcp) {
    tcp.tcbs.retain(|_, t| !(t.orphan && t.state == State::Closed));
}

fn initial_seq(a: u16, b: u16) -> u32 {
    (now() as u32).wrapping_mul(2654435761) ^ ((a as u32) << 16 | b as u32)
}

/// Timer tick: retransmissions and TIME-WAIT expiry (boot CPU, interrupt context).
pub fn tick() {
    let woke = without_interrupts(|| {
        // Skip this tick if a syscall on another CPU holds the table
        let Some(mut tcp) = TCP.try_lock() else { return false };
        let t_now = now();
        let mut changed = false;
        for t in tcp.tcbs.values_mut() {
            if t.rto_at.map_or(false, |at| t_now >= at) {
                retransmit(t);
                changed |= t.state == State::Closed; // gave up: readers must see the error
            }
            if t.state == State::TimeWait && t_now >= t.time_wait_until {
                t.state = State::Closed;
                changed = true;
            }
        }
        reap(&mut tcp);
        changed || core::mem::take(&mut tcp.wake)
    });
    if woke {
        crate::process::wake_blocked();
    }
}

// ---------------------------------------------------------------------------
// Socket interface (called from syscalls)
// ---------------------------------------------------------------------------

pub enum IoResult {
    Done(usize),
    WouldBlock,
    Closed,  // end of stream (read) or connection gone
    Error,   // reset / timed out
}

/// Start listening on `port`.
pub fn listen(port: u16, backlog: usize) -> bool {
    with_tcp(|tcp| {
        if tcp.listeners.contains_key(&port) {
            return false;
        }
        tcp.listeners.insert(port, Listener { backlog: VecDeque::new(), max: core::cmp::max(backlog, 1) });
        true
    })
}

/// Stop listening; connections not yet accepted are reset.
pub fn unlisten(port: u16) {
    with_tcp(|tcp| {
        tcp.listeners.remove(&port);
        for t in tcp.tcbs.values_mut().filter(|t| t.listener == Some(port)) {
            emit(t, RST, t.snd_nxt, &[]);
            t.state = State::Closed;
            t.orphan = true;
        }
        reap(tcp);
    });
    super::process_loopback();
}

/// Take an established connection from the listener's queue:
/// (connection id, peer ip, peer port).
pub fn accept(port: u16) -> Option<(usize, [u8; 4], u16)> {
    with_tcp(|tcp| {
        let id = tcp.listeners.get_mut(&port)?.backlog.pop_front()?;
        let t = tcp.tcbs.get_mut(&id)?;
        t.listener = None;
        Some((id, t.remote_ip, t.remote_port))
    })
}

/// Begin an active open. Returns the connection id.
pub fn connect(remote_ip: [u8; 4], remote_port: u16, local_port: u16) -> usize {
    let id = with_tcp(|tcp| {
        let local_port = if local_port != 0 { local_port } else {
            let p = tcp.next_port;
            tcp.next_port = if p >= 65000 { 49152 } else { p + 1 };
            p
        };
        let local_ip = if remote_ip[0] == 127 { super::LOOPBACK_IP } else { super::OUR_IP };
        let iss = initial_seq(local_port, remote_port);
        let t = Tcb {
            state: State::SynSent,
            local_ip, local_port, remote_ip, remote_port,
            iss, snd_una: iss, snd_nxt: iss.wrapping_add(1), snd_wnd: 0,
            rcv_nxt: 0,
            send_buf: VecDeque::new(), recv_buf: VecDeque::new(),
            fin_queued: false, fin_sent: false, peer_fin: false, reset: false,
            rto_at: Some(now() + RTO_TICKS), retries: 0, time_wait_until: 0,
            listener: None, orphan: false,
        };
        emit(&t, SYN, iss, &[]);
        let id = tcp.next_id;
        tcp.next_id += 1;
        tcp.tcbs.insert(id, t);
        id
    });
    super::process_loopback();
    id
}

/// Connection progress for connect(): Some(true) established, Some(false)
/// failed, None still connecting.
pub fn connect_status(id: usize) -> Option<bool> {
    with_tcp(|tcp| match tcp.tcbs.get(&id) {
        None => Some(false),
        Some(t) if t.reset || t.state == State::Closed => Some(false),
        Some(t) if t.state == State::SynSent => None,
        Some(_) => Some(true),
    })
}

/// Read received data.
pub fn recv(id: usize, buf: &mut [u8]) -> IoResult {
    let r = with_tcp(|tcp| {
        let Some(t) = tcp.tcbs.get_mut(&id) else { return IoResult::Closed };
        if !t.recv_buf.is_empty() {
            let was_full = t.recv_buf.len() >= RECV_CAP / 2;
            let n = core::cmp::min(buf.len(), t.recv_buf.len());
            for (i, b) in t.recv_buf.drain(..n).enumerate() {
                buf[i] = b;
            }
            if was_full {
                send_ack(t); // window update: the peer may be waiting for space
            }
            return IoResult::Done(n);
        }
        if t.reset { return IoResult::Error; }
        if t.peer_fin || t.state == State::Closed { return IoResult::Closed; }
        IoResult::WouldBlock
    });
    super::process_loopback();
    r
}

/// Queue data for sending. Returns how much was queued (0 = buffer full).
pub fn send(id: usize, data: &[u8]) -> IoResult {
    let r = with_tcp(|tcp| {
        let Some(t) = tcp.tcbs.get_mut(&id) else { return IoResult::Error };
        if t.reset { return IoResult::Error; }
        if !matches!(t.state, State::Established | State::CloseWait) || t.fin_queued {
            return IoResult::Closed;
        }
        let n = core::cmp::min(SEND_CAP - t.send_buf.len(), data.len());
        if n == 0 {
            return IoResult::WouldBlock;
        }
        t.send_buf.extend(&data[..n]);
        output(t);
        IoResult::Done(n)
    });
    super::process_loopback();
    r
}

/// The socket was closed: finish the connection gracefully in the background.
pub fn close(id: usize) {
    with_tcp(|tcp| {
        if let Some(t) = tcp.tcbs.get_mut(&id) {
            t.orphan = true;
            match t.state {
                State::Established | State::CloseWait => {
                    t.fin_queued = true;
                    output(t);
                }
                State::SynSent | State::SynReceived => t.state = State::Closed,
                _ => {}
            }
        }
        reap(tcp);
    });
    super::process_loopback();
}

/// For `netstat`: (local, remote, state) of every connection, plus listeners.
pub fn connections() -> Vec<alloc::string::String> {
    with_tcp(|tcp| {
        let mut out = Vec::new();
        for port in tcp.listeners.keys() {
            out.push(alloc::format!("tcp  *:{:<5}               LISTEN", port));
        }
        for t in tcp.tcbs.values() {
            let ip = |a: [u8; 4]| alloc::format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
            out.push(alloc::format!("tcp  {}:{} -> {}:{}  {:?}",
                ip(t.local_ip), t.local_port, ip(t.remote_ip), t.remote_port, t.state));
        }
        out
    })
}
