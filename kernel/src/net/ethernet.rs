#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct EthernetHeader {
    pub dest_mac: [u8; 6],
    pub src_mac: [u8; 6],
    pub ethertype: u16,
}

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;

/// Handle a received frame (called from the NIC interrupt).
pub fn handle_packet(data: &[u8]) {
    if data.len() < 14 {
        return;
    }
    let dest: [u8; 6] = data[0..6].try_into().unwrap();
    let src: [u8; 6] = data[6..12].try_into().unwrap();
    let ethertype = u16::from_be_bytes([data[12], data[13]]);

    // The NIC is in promiscuous mode: keep only frames for us or broadcast
    if dest != super::OUR_MAC && dest != [0xFF; 6] {
        return;
    }

    match ethertype {
        ETHERTYPE_ARP => super::arp::handle_packet(&data[14..]),
        ETHERTYPE_IPV4 => {
            // Remember who sent it, so replies need no ARP round trip
            if data.len() >= 14 + 20 {
                let src_ip: [u8; 4] = data[26..30].try_into().unwrap();
                super::arp::learn(src_ip, src);
            }
            super::ipv4::handle_packet(&data[14..]);
        }
        _ => {}
    }
}

/// Wrap `payload` in an Ethernet header and transmit it.
pub fn send(dest_mac: [u8; 6], ethertype: u16, payload: &[u8]) {
    let mut frame = alloc::vec![0u8; 14 + payload.len()];
    frame[0..6].copy_from_slice(&dest_mac);
    frame[6..12].copy_from_slice(&super::OUR_MAC);
    frame[12..14].copy_from_slice(&ethertype.to_be_bytes());
    frame[14..].copy_from_slice(payload);
    super::rtl8139::send_packet(&frame);
}
