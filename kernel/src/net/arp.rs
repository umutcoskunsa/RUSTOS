/// ARP: resolve IPv4 addresses on the local network to MAC addresses.
use alloc::collections::BTreeMap;
use spin::Mutex;
use super::{GATEWAY_IP, OUR_IP, OUR_MAC};

static CACHE: Mutex<BTreeMap<[u8; 4], [u8; 6]>> = Mutex::new(BTreeMap::new());

pub fn learn(ip: [u8; 4], mac: [u8; 6]) {
    if mac != [0xFF; 6] && ip != [0; 4] {
        x86_64::instructions::interrupts::without_interrupts(|| CACHE.lock().insert(ip, mac));
    }
}

/// The MAC to send a packet for `ip` to: the host itself on our /24 subnet,
/// otherwise the gateway. Returns None (and asks the network) if not known yet;
/// the caller's retransmission will try again once the reply has arrived.
pub fn resolve(ip: [u8; 4]) -> Option<[u8; 6]> {
    let next_hop = if ip[..3] == OUR_IP[..3] { ip } else { GATEWAY_IP };
    let known = x86_64::instructions::interrupts::without_interrupts(|| CACHE.lock().get(&next_hop).copied());
    if known.is_none() {
        send_request(next_hop);
    }
    known
}

fn send(oper: u16, target_mac: [u8; 6], target_ip: [u8; 4], dest_mac: [u8; 6]) {
    let mut arp = [0u8; 28];
    arp[0..2].copy_from_slice(&1u16.to_be_bytes());      // Ethernet
    arp[2..4].copy_from_slice(&0x0800u16.to_be_bytes()); // IPv4
    arp[4] = 6;
    arp[5] = 4;
    arp[6..8].copy_from_slice(&oper.to_be_bytes());
    arp[8..14].copy_from_slice(&OUR_MAC);
    arp[14..18].copy_from_slice(&OUR_IP);
    arp[18..24].copy_from_slice(&target_mac);
    arp[24..28].copy_from_slice(&target_ip);
    super::ethernet::send(dest_mac, super::ethernet::ETHERTYPE_ARP, &arp);
}

pub fn send_request(target_ip: [u8; 4]) {
    send(1, [0; 6], target_ip, [0xFF; 6]);
}

pub fn handle_packet(data: &[u8]) {
    if data.len() < 28 { return; }
    let oper = u16::from_be_bytes([data[6], data[7]]);
    let sender_mac: [u8; 6] = data[8..14].try_into().unwrap();
    let sender_ip: [u8; 4] = data[14..18].try_into().unwrap();
    let target_ip: [u8; 4] = data[24..28].try_into().unwrap();

    learn(sender_ip, sender_mac);
    if oper == 1 && target_ip == OUR_IP {
        send(2, sender_mac, sender_ip, sender_mac); // reply: we are OUR_IP
    }
}
