//! Lightweight in-process RFC 1035 DNS resolver + upstream forwarder for
//! Android's rootless `VpnService` tunnel.
//!
//! Intercepts UDP port 53 packets sent to the virtual DNS IP (`100.100.100.53`)
//! inside the TUN interface:
//! - Queries matching local innernet peer names (`<peer>.<iface>.wg` or `<peer>`)
//!   are answered immediately in memory (<0.1ms) with A / AAAA records.
//! - All other queries are forwarded over a `VpnService.protect()`-ed UDP socket
//!   to upstream DNS (`1.1.1.1:53`, fallback `8.8.8.8:53`) on a worker thread.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    os::unix::io::{AsRawFd, RawFd},
    time::Duration,
};

pub const VIRTUAL_DNS_IPV4: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 53);
const DNS_PORT: u16 = 53;
const DNS_TTL_SECS: u32 = 60;
const UPSTREAM_DNS: &[(Ipv4Addr, u16)] = &[
    (Ipv4Addr::new(1, 1, 1, 1), 53),
    (Ipv4Addr::new(8, 8, 8, 8), 53),
];

const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;
const QCLASS_IN: u16 = 1;

#[derive(Debug, Clone)]
pub struct ParsedDnsPacket {
    pub client_ip: Ipv4Addr,
    pub client_port: u16,
    pub dns_payload: Vec<u8>,
}

/// Check if an IPv4 packet read from TUN is a UDP query to `100.100.100.53:53`.
pub fn parse_virtual_dns_query(packet: &[u8]) -> Option<ParsedDnsPacket> {
    if packet.len() < 28 || (packet[0] >> 4) != 4 {
        return None;
    }
    let ihl = ((packet[0] & 0x0F) as usize) * 4;
    if ihl < 20 || packet.len() < ihl + 8 {
        return None;
    }
    // Must be UDP (protocol 17)
    if packet[9] != 17 {
        return None;
    }
    let dst_ip = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
    if dst_ip != VIRTUAL_DNS_IPV4 {
        return None;
    }
    let dst_port = u16::from_be_bytes([packet[ihl + 2], packet[ihl + 3]]);
    if dst_port != DNS_PORT {
        return None;
    }
    let client_ip = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
    let client_port = u16::from_be_bytes([packet[ihl], packet[ihl + 1]]);
    let udp_len = u16::from_be_bytes([packet[ihl + 4], packet[ihl + 5]]) as usize;
    if udp_len < 8 || ihl + udp_len > packet.len() {
        return None;
    }
    let dns_payload = packet[ihl + 8..ihl + udp_len].to_vec();
    if dns_payload.len() < 12 {
        return None;
    }

    Some(ParsedDnsPacket {
        client_ip,
        client_port,
        dns_payload,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DnsQuestion {
    qname: String,
    qtype: u16,
    qclass: u16,
    question_end: usize,
}

fn parse_question(dns: &[u8]) -> Option<DnsQuestion> {
    if dns.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([dns[4], dns[5]]);
    if qdcount == 0 {
        return None;
    }

    let mut pos = 12usize;
    let mut labels = Vec::new();
    while pos < dns.len() {
        let len = dns[pos] as usize;
        pos += 1;
        if len == 0 {
            break;
        }
        // Compression pointers are not expected in queries; bail safely if malformed.
        if (len & 0xC0) != 0 || pos + len > dns.len() {
            return None;
        }
        let label = std::str::from_utf8(&dns[pos..pos + len]).ok()?;
        labels.push(label.to_ascii_lowercase());
        pos += len;
    }
    if pos + 4 > dns.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([dns[pos], dns[pos + 1]]);
    let qclass = u16::from_be_bytes([dns[pos + 2], dns[pos + 3]]);
    Some(DnsQuestion {
        qname: labels.join("."),
        qtype,
        qclass,
        question_end: pos + 4,
    })
}

/// Attempt to answer a DNS query from the local innernet peer table.
/// Returns `Some(dns_response_bytes)` if the domain belongs to our local table
/// (or ends with `.wg`), or `None` if it should be forwarded to upstream DNS.
pub fn try_answer_local(dns_query: &[u8], records: &HashMap<String, IpAddr>) -> Option<Vec<u8>> {
    let q = parse_question(dns_query)?;
    if q.qclass != QCLASS_IN {
        return None;
    }

    let lookup_name = q.qname.trim_end_matches('.');
    let matched_ip = records.get(lookup_name).copied();

    // If not in our local table and not a `.wg` name, let upstream DNS handle it.
    if matched_ip.is_none() && !lookup_name.ends_with(".wg") {
        return None;
    }

    let id = &dns_query[0..2];
    let rd = dns_query[2] & 0x01; // preserve Recursion Desired bit

    let (rcode, answer_ip): (u8, Option<IpAddr>) = match matched_ip {
        None => (3, None), // NXDOMAIN for unknown *.wg names
        Some(ip) => match (q.qtype, ip) {
            (QTYPE_A, IpAddr::V4(_)) => (0, Some(ip)),
            (QTYPE_AAAA, IpAddr::V6(_)) => (0, Some(ip)),
            // Valid name exists, but no record of the requested type -> NOERROR + 0 answers
            _ => (0, None),
        },
    };

    let ancount: u16 = if answer_ip.is_some() { 1 } else { 0 };
    let mut resp = Vec::with_capacity(q.question_end + 32);

    // DNS Header (12 bytes)
    resp.extend_from_slice(id);
    // QR=1 (0x80), AA=1 (0x04), RD preserved
    resp.push(0x84 | rd);
    // RA=1 (0x80) | RCODE
    resp.push(0x80 | (rcode & 0x0F));
    resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    resp.extend_from_slice(&ancount.to_be_bytes()); // ANCOUNT
    resp.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    resp.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT

    // Echo original question section verbatim
    resp.extend_from_slice(&dns_query[12..q.question_end]);

    if let Some(ip) = answer_ip {
        // Name pointer to offset 12 (0xC00C)
        resp.extend_from_slice(&[0xC0, 0x0C]);
        match ip {
            IpAddr::V4(v4) => {
                resp.extend_from_slice(&QTYPE_A.to_be_bytes());
                resp.extend_from_slice(&QCLASS_IN.to_be_bytes());
                resp.extend_from_slice(&DNS_TTL_SECS.to_be_bytes());
                resp.extend_from_slice(&4u16.to_be_bytes());
                resp.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                resp.extend_from_slice(&QTYPE_AAAA.to_be_bytes());
                resp.extend_from_slice(&QCLASS_IN.to_be_bytes());
                resp.extend_from_slice(&DNS_TTL_SECS.to_be_bytes());
                resp.extend_from_slice(&16u16.to_be_bytes());
                resp.extend_from_slice(&v6.octets());
            }
        }
    }

    Some(resp)
}

/// Forward a DNS query over a protected UDP socket to upstream DNS servers.
pub fn forward_upstream<F>(dns_query: &[u8], protect_fd: F) -> Option<Vec<u8>>
where
    F: Fn(RawFd),
{
    let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).ok()?;
    protect_fd(sock.as_raw_fd());
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));

    let mut buf = [0u8; 4096];
    for &(ip, port) in UPSTREAM_DNS {
        let target = SocketAddr::from((ip, port));
        if sock.send_to(dns_query, target).is_err() {
            continue;
        }
        if let Ok((n, _)) = sock.recv_from(&mut buf) {
            if n >= 12 {
                return Some(buf[..n].to_vec());
            }
        }
    }
    None
}

/// Wrap a raw DNS response payload into an IPv4 + UDP packet from
/// `100.100.100.53:53` to `client_ip:client_port` with valid IPv4 & UDP checksums.
pub fn build_ipv4_udp_response(
    client_ip: Ipv4Addr,
    client_port: u16,
    dns_payload: &[u8],
) -> Vec<u8> {
    let udp_len = (8 + dns_payload.len()) as u16;
    let total_len = 20u16 + udp_len;
    let mut pkt = vec![0u8; total_len as usize];

    // IPv4 Header (20 bytes)
    pkt[0] = 0x45; // IPv4, IHL=5
    pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
    pkt[6] = 0x40; // Don't Fragment
    pkt[8] = 64; // TTL
    pkt[9] = 17; // UDP
    pkt[12..16].copy_from_slice(&VIRTUAL_DNS_IPV4.octets());
    pkt[16..20].copy_from_slice(&client_ip.octets());

    let ip_ck = internet_checksum(&pkt[0..20]);
    pkt[10..12].copy_from_slice(&ip_ck.to_be_bytes());

    // UDP Header (8 bytes)
    pkt[20..22].copy_from_slice(&DNS_PORT.to_be_bytes());
    pkt[22..24].copy_from_slice(&client_port.to_be_bytes());
    pkt[24..26].copy_from_slice(&udp_len.to_be_bytes());
    pkt[28..].copy_from_slice(dns_payload);

    let udp_ck = udp_ipv4_checksum(VIRTUAL_DNS_IPV4, client_ip, &pkt[20..]);
    pkt[26..28].copy_from_slice(&udp_ck.to_be_bytes());

    pkt
}

fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u32::from(u16::from_be_bytes([data[i], data[i + 1]]));
        i += 2;
    }
    if i < data.len() {
        sum += u32::from(u16::from_be_bytes([data[i], 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn udp_ipv4_checksum(src: Ipv4Addr, dst: Ipv4Addr, udp_segment: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let s = src.octets();
    let d = dst.octets();
    sum += u32::from(u16::from_be_bytes([s[0], s[1]]));
    sum += u32::from(u16::from_be_bytes([s[2], s[3]]));
    sum += u32::from(u16::from_be_bytes([d[0], d[1]]));
    sum += u32::from(u16::from_be_bytes([d[2], d[3]]));
    sum += 17u32;
    sum += udp_segment.len() as u32;

    let mut i = 0;
    while i + 1 < udp_segment.len() {
        if i != 6 {
            sum += u32::from(u16::from_be_bytes([udp_segment[i], udp_segment[i + 1]]));
        }
        i += 2;
    }
    if i < udp_segment.len() {
        sum += u32::from(u16::from_be_bytes([udp_segment[i], 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let ck = !(sum as u16);
    if ck == 0 {
        0xFFFF
    } else {
        ck
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_test_dns_query(id: u16, domain: &str, qtype: u16) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&[0x01, 0x00]); // RD=1
        buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        buf.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        for label in domain.split('.') {
            buf.push(label.len() as u8);
            buf.extend_from_slice(label.as_bytes());
        }
        buf.push(0);
        buf.extend_from_slice(&qtype.to_be_bytes());
        buf.extend_from_slice(&QCLASS_IN.to_be_bytes());
        buf
    }

    #[test]
    fn test_local_dns_a_record_and_packet_wrap() {
        let mut records = HashMap::new();
        records.insert(
            "nas.mired.wg".to_string(),
            IpAddr::V4(Ipv4Addr::new(10, 42, 0, 10)),
        );
        records.insert("nas".to_string(), IpAddr::V4(Ipv4Addr::new(10, 42, 0, 10)));

        let query = build_test_dns_query(0x1234, "NAS.mired.wg", QTYPE_A);
        let resp = try_answer_local(&query, &records).expect("should answer locally");

        assert_eq!(&resp[0..2], &[0x12, 0x34]); // ID matches
        assert_eq!(resp[2] & 0x80, 0x80); // QR = 1
        assert_eq!(resp[3] & 0x0F, 0); // NOERROR
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 1); // ANCOUNT = 1
        assert_eq!(&resp[resp.len() - 4..], &[10, 42, 0, 10]);

        // Verify AAAA for IPv4-only peer returns NOERROR with 0 answers
        let query6 = build_test_dns_query(0x5678, "nas.mired.wg", QTYPE_AAAA);
        let resp6 = try_answer_local(&query6, &records).expect("should answer NOERROR empty");
        assert_eq!(resp6[3] & 0x0F, 0); // NOERROR
        assert_eq!(u16::from_be_bytes([resp6[6], resp6[7]]), 0); // ANCOUNT = 0

        // Verify external domain returns None (forwarded upstream)
        let ext_query = build_test_dns_query(0x9999, "example.com", QTYPE_A);
        assert!(try_answer_local(&ext_query, &records).is_none());

        // Verify IPv4 + UDP response packet wraps cleanly with valid checksums
        let client_ip = Ipv4Addr::new(10, 42, 0, 5);
        let pkt = build_ipv4_udp_response(client_ip, 54321, &resp);
        assert_eq!(internet_checksum(&pkt[0..20]), 0);
        assert_eq!(&pkt[12..16], &VIRTUAL_DNS_IPV4.octets());
        assert_eq!(&pkt[16..20], &client_ip.octets());
    }
}
