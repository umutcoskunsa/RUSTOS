/// IPv4: header checksum, input dispatch to TCP/UDP, and output (to the NIC or
/// the loopback queue).
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

/// Internet checksum (RFC 1071) over `data`, continuing from a partial `sum`.
pub fn checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    sum
}

pub fn checksum_finish(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub fn calculate_checksum(data: &[u8]) -> u16 {
    checksum_finish(checksum_add(0, data))
}

/// Handle a received IPv4 packet.
pub fn handle_packet(data: &[u8]) {
    if data.len() < 20 || data[0] >> 4 != 4 {
        return;
    }
    let header_len = ((data[0] & 0x0F) as usize) * 4;
    let total_len = u16::from_be_bytes([data[2], data[3]]) as usize;
    if header_len < 20 || total_len < header_len || total_len > data.len() {
        return;
    }
    if calculate_checksum(&data[..header_len]) != 0 {
        return; // corrupted header
    }
    // Fragments are not reassembled
    let frag = u16::from_be_bytes([data[6], data[7]]);
    if frag & 0x3FFF != 0 {
        return;
    }
    let protocol = data[9];
    let src: [u8; 4] = data[12..16].try_into().unwrap();
    let dst: [u8; 4] = data[16..20].try_into().unwrap();
    if !super::is_local(dst) {
        return;
    }
    let payload = &data[header_len..total_len];
    match protocol {
        PROTO_TCP => super::tcp::input(src, dst, payload),
        PROTO_UDP => super::udp::handle_packet(payload),
        _ => {}
    }
}

/// Send `payload` as an IPv4 packet from `src` to `dst`.
pub fn send(src: [u8; 4], dst: [u8; 4], protocol: u8, payload: &[u8]) {
    let total = 20 + payload.len();
    let mut packet = alloc::vec![0u8; total];
    packet[0] = 0x45;                                  // version 4, header 20 bytes
    packet[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    packet[6] = 0x40;                                  // don't fragment
    packet[8] = 64;                                    // TTL
    packet[9] = protocol;
    packet[12..16].copy_from_slice(&src);
    packet[16..20].copy_from_slice(&dst);
    let sum = calculate_checksum(&packet[..20]);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet[20..].copy_from_slice(payload);

    if super::is_local(dst) {
        super::queue_loopback(packet);
    } else if let Some(mac) = super::arp::resolve(dst) {
        super::ethernet::send(mac, super::ethernet::ETHERTYPE_IPV4, &packet);
    }
    // else: dropped until ARP resolves; TCP retransmits
}
