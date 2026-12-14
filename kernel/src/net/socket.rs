/// TCP sockets as file descriptors (FileDescriptor::Socket). The socket owns
/// its connection or listening port; dropping the last reference closes it.
use spin::Mutex;
use super::tcp;

pub enum SockState {
    /// Created; `port` is set by bind (0 = pick one on connect)
    Unbound { port: u16 },
    Listening(u16),
    Connected(usize),
}

pub struct Socket {
    pub state: Mutex<SockState>,
}

impl Socket {
    pub fn new() -> Self {
        Socket { state: Mutex::new(SockState::Unbound { port: 0 }) }
    }

    /// Connection id, if connected.
    pub fn connection(&self) -> Option<usize> {
        match *self.state.lock() {
            SockState::Connected(id) => Some(id),
            _ => None,
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        match *self.state.lock() {
            SockState::Listening(port) => tcp::unlisten(port),
            SockState::Connected(id) => tcp::close(id),
            SockState::Unbound { .. } => {}
        }
    }
}

/// Parse a struct sockaddr_in: family (2, little endian), port (big endian), address.
pub fn parse_sockaddr(raw: &[u8]) -> Option<([u8; 4], u16)> {
    if raw.len() < 8 || u16::from_le_bytes([raw[0], raw[1]]) != 2 {
        return None;
    }
    let port = u16::from_be_bytes([raw[2], raw[3]]);
    Some((raw[4..8].try_into().unwrap(), port))
}

pub fn encode_sockaddr(ip: [u8; 4], port: u16) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..2].copy_from_slice(&2u16.to_le_bytes());
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&ip);
    out
}
