//! End-to-end integration test: VirtualNet → NAT → real internet.
//!
//! This test drives the Soc's MMIO registers exactly as firmware would, then sends
//! a TCP SYN through the network frame interface. The NAT opens a real TCP connection
//! to httpbin.org:80 and relays data. A successful HTTP GET proves real internet works
//! through the emulator's stack.
//!
//! Skipped (returns Ok) when the network is unreachable (CI without internet).

use fm1_core::Bus;
use fm1_soc::net::VirtualNet;

const STA_MAC: [u8; 6] = [0x02, 0x53, 0x49, 0x4d, 0x00, 0x15];
const GW_MAC: [u8; 6] = [0x02, 0x53, 0x49, 0x4d, 0x00, 0x02];
const STA_IP: [u8; 4] = [10, 0, 2, 15];

fn be16(b: &[u8]) -> u16 {
    ((b[0] as u16) << 8) | b[1] as u16
}
fn put_be16(b: &mut [u8], v: u16) {
    b[0] = (v >> 8) as u8;
    b[1] = v as u8;
}
fn put_be32(b: &mut [u8], v: u32) {
    b[0] = (v >> 24) as u8;
    b[1] = (v >> 16) as u8;
    b[2] = (v >> 8) as u8;
    b[3] = v as u8;
}
fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += be16(&data[i..]) as u32;
        i += 2;
    }
    if i < data.len() {
        sum += (data[i] as u32) << 8;
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !sum as u16
}

fn tcp_checksum(src_ip: [u8; 4], dst_ip: [u8; 4], tcp: &[u8]) -> u16 {
    let mut pseudo = Vec::with_capacity(12 + tcp.len());
    pseudo.extend_from_slice(&src_ip);
    pseudo.extend_from_slice(&dst_ip);
    pseudo.push(0);
    pseudo.push(6);
    pseudo.push((tcp.len() >> 8) as u8);
    pseudo.push(tcp.len() as u8);
    pseudo.extend_from_slice(tcp);
    checksum(&pseudo)
}

fn make_tcp_frame(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    data: &[u8],
) -> Vec<u8> {
    let tcp_len = 20 + data.len();
    let ip_len = 20 + tcp_len;
    let mut frame = vec![0u8; 14 + ip_len];
    frame[0..6].copy_from_slice(&GW_MAC);
    frame[6..12].copy_from_slice(&STA_MAC);
    frame[12] = 0x08;
    frame[13] = 0x00;
    // IP header
    frame[14] = 0x45;
    put_be16(&mut frame[16..], ip_len as u16);
    frame[22] = 64;
    frame[23] = 6; // TCP
    frame[26..30].copy_from_slice(&src_ip);
    frame[30..34].copy_from_slice(&dst_ip);
    let ck = checksum(&frame[14..34]);
    put_be16(&mut frame[24..], ck);
    // TCP header
    put_be16(&mut frame[34..], src_port);
    put_be16(&mut frame[36..], dst_port);
    put_be32(&mut frame[38..], seq);
    put_be32(&mut frame[42..], ack);
    frame[46] = 0x50; // data offset = 5
    frame[47] = flags;
    put_be16(&mut frame[48..], 65535); // window
    if !data.is_empty() {
        frame[54..54 + data.len()].copy_from_slice(data);
    }
    // TCP checksum
    let tcp_ck = tcp_checksum(src_ip, dst_ip, &frame[34..34 + tcp_len]);
    put_be16(&mut frame[50..], tcp_ck);
    frame
}

/// The wall clock in milliseconds: the NAT's timeouts over real sockets run on it here.
fn wall_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
}

/// Test real internet: DNS + TCP HTTP GET through VirtualNet + NAT.
/// Ignored by default (it opens real connections; offline it stalls on the probes):
/// `cargo test -p fm1-soc -- --ignored real_internet_http_get`.
#[test]
#[ignore = "real network: cargo test -p fm1-soc -- --ignored real_internet_http_get"]
fn real_internet_http_get() {
    // Quick connectivity check: try a few well-known servers
    let targets = ["1.1.1.1:80", "8.8.8.8:53", "93.184.216.34:80"];
    let mut reachable = None;
    for t in &targets {
        let addr: std::net::SocketAddr = t.parse().unwrap();
        if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(3)).is_ok() {
            reachable = Some(addr);
            break;
        }
    }
    let Some(target) = reachable else {
        eprintln!("SKIP: no internet connectivity, skipping real internet test");
        return;
    };
    eprintln!("Internet probe OK: {}", target);

    let mut vnet = VirtualNet::new();
    vnet.enable_nat(false);
    vnet.poll(wall_ms()); // the NAT's clock is the wall clock here

    // Step 1: DNS lookup for "example.com"
    let mut dns = vec![0u8; 12];
    dns[0] = 0xCA;
    dns[1] = 0xFE;
    dns[5] = 1; // qdcount
    dns.extend_from_slice(&[7]);
    dns.extend_from_slice(b"example");
    dns.extend_from_slice(&[3]);
    dns.extend_from_slice(b"com");
    dns.push(0);
    dns.extend_from_slice(&[0, 1, 0, 1]); // type A, class IN

    let dns_frame = make_dns_frame(&dns);
    let replies = vnet.handle(&dns_frame);
    assert_eq!(replies.len(), 1, "DNS should reply");
    assert_eq!(vnet.stats.dns_answers, 1);

    // Step 2: TCP SYN to the real server
    // DNS resolves everything to 10.0.2.3, but NAT connects to the real IP.
    // Use whichever target the probe found reachable.
    let server_ip: [u8; 4] = match target.ip() {
        std::net::IpAddr::V4(v4) => v4.octets(),
        _ => unreachable!(),
    };
    let server_port = if target.port() == 53 { 80 } else { target.port() };
    let client_port: u16 = 49152;
    let client_seq: u32 = 1000;

    let syn = make_tcp_frame(STA_IP, server_ip, client_port, server_port, client_seq, 0, 0x02, &[]);
    let mut replies = vnet.handle(&syn);
    // the host connect runs on a thread of its own: the SYN-ACK (or RST) comes from a later poll
    let mut waited = 0;
    while replies.is_empty() && waited < 120 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        waited += 1;
        replies = vnet.poll(wall_ms());
    }
    assert!(!replies.is_empty(), "TCP SYN should produce a response");
    let reply = &replies[0];

    // Check it's a TCP response
    assert!(reply.len() >= 54, "response too short");
    let reply_flags = reply[14 + 20 + 13]; // IP header + TCP flags offset
    if reply_flags & 0x04 != 0 {
        eprintln!("SKIP: got RST (server refused connection), but NAT path works");
        assert!(vnet.nat.as_ref().unwrap().stats.tcp_connects == 0);
        return;
    }
    assert_eq!(reply_flags & 0x12, 0x12, "expected SYN|ACK");
    assert!(
        vnet.nat.as_ref().unwrap().stats.tcp_connects >= 1,
        "NAT should have opened a real TCP connection"
    );

    // Extract server's seq number from SYN-ACK
    let server_seq = u32::from_be_bytes(reply[38..42].try_into().unwrap());
    let server_ack = u32::from_be_bytes(reply[42..46].try_into().unwrap());
    assert_eq!(server_ack, client_seq + 1, "server should ACK our SYN");

    // Step 3: ACK the SYN-ACK
    let ack = make_tcp_frame(
        STA_IP,
        server_ip,
        client_port,
        server_port,
        client_seq + 1,
        server_seq + 1,
        0x10, // ACK
        &[],
    );
    let _ = vnet.handle(&ack);

    // Step 4: Send HTTP GET
    let host = format!("{}", target.ip());
    let http_req = format!("GET / HTTP/1.0\r\nHost: {}\r\n\r\n", host);
    let get = make_tcp_frame(
        STA_IP,
        server_ip,
        client_port,
        server_port,
        client_seq + 1,
        server_seq + 1,
        0x18, // PSH|ACK
        http_req.as_bytes(),
    );
    let _ = vnet.handle(&get);

    // Step 5: Poll for response data
    let mut got_data = false;
    for _ in 0..200 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let frames = vnet.poll(wall_ms());
        for f in &frames {
            if f.len() > 54 {
                let flags = f[14 + 20 + 13];
                let data_start = 14 + 20 + 20;
                if f.len() > data_start && (flags & 0x08 != 0 || flags & 0x10 != 0) {
                    let body = &f[data_start..];
                    let text = String::from_utf8_lossy(body);
                    if text.contains("HTTP/1.") {
                        eprintln!("Got HTTP response ({} bytes): {}", body.len(), &text[..text.len().min(100)]);
                        got_data = true;
                    }
                }
            }
        }
        if got_data {
            break;
        }
    }

    assert!(got_data, "should have received HTTP response data from example.com");
    assert!(
        vnet.nat.as_ref().unwrap().stats.tcp_bytes_in > 0,
        "NAT should have received bytes from the real server"
    );
    eprintln!(
        "Real internet test PASSED: {} bytes received",
        vnet.nat.as_ref().unwrap().stats.tcp_bytes_in
    );
}

fn make_dns_frame(dns: &[u8]) -> Vec<u8> {
    let dns_ip: [u8; 4] = [10, 0, 2, 3];
    let udp_len = 8 + dns.len();
    let ip_len = 20 + udp_len;
    let mut frame = vec![0u8; 14 + ip_len];
    frame[0..6].copy_from_slice(&GW_MAC);
    frame[6..12].copy_from_slice(&STA_MAC);
    frame[12] = 0x08;
    frame[13] = 0x00;
    frame[14] = 0x45;
    put_be16(&mut frame[16..], ip_len as u16);
    frame[22] = 64;
    frame[23] = 17; // UDP
    frame[26..30].copy_from_slice(&STA_IP);
    frame[30..34].copy_from_slice(&dns_ip);
    let ck = checksum(&frame[14..34]);
    put_be16(&mut frame[24..], ck);
    put_be16(&mut frame[34..], 12345);
    put_be16(&mut frame[36..], 53);
    put_be16(&mut frame[38..], udp_len as u16);
    frame[42..42 + dns.len()].copy_from_slice(dns);
    frame
}

/// The NAT over the host's own sockets, offline: a listener on 127.0.0.1. The SYN-ACK
/// comes from a later poll (the connect runs on a thread of its own), then data both
/// ways, and the host's close reaches the guest as a FIN.
#[test]
fn nat_connects_through_a_loopback_listener() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0u8; 64];
        let mut got = Vec::new();
        while !got.ends_with(b"ping") {
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "the client went away");
            got.extend_from_slice(&buf[..n]);
        }
        s.write_all(b"pong").unwrap();
        // (s dropped: the host closes)
    });
    let mut vnet = VirtualNet::new();
    vnet.enable_nat(true); // (loopback is the LAN)
    vnet.poll(wall_ms()); // the NAT's clock is the wall clock here (the chip's tick, in the emulator)
    let host = [127, 0, 0, 1];
    let (cport, cseq) = (49153u16, 7000u32);
    let mut replies = vnet.handle(&make_tcp_frame(STA_IP, host, cport, port, cseq, 0, 0x02, &[]));
    let mut waited = 0;
    while replies.is_empty() && waited < 100 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        waited += 1;
        replies = vnet.poll(wall_ms());
    }
    assert_eq!(replies.len(), 1, "a SYN-ACK");
    assert_eq!(replies[0][47] & 0x12, 0x12, "SYN|ACK");
    let sseq = u32::from_be_bytes(replies[0][38..42].try_into().unwrap());
    assert_eq!(u32::from_be_bytes(replies[0][42..46].try_into().unwrap()), cseq + 1);
    assert!(vnet.handle(&make_tcp_frame(STA_IP, host, cport, port, cseq + 1, sseq + 1, 0x10, &[])).is_empty());
    let acked = vnet.handle(&make_tcp_frame(STA_IP, host, cport, port, cseq + 1, sseq + 1, 0x18, b"ping"));
    assert_eq!(acked.len(), 1);
    assert_eq!(u32::from_be_bytes(acked[0][42..46].try_into().unwrap()), cseq + 5);
    let mut got = Vec::new();
    let mut fin = false;
    for _ in 0..200 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        for f in vnet.poll(wall_ms()) {
            if f.len() > 54 {
                got.extend_from_slice(&f[54..]);
            }
            if f[47] & 0x01 != 0 {
                fin = true;
            }
        }
        if fin {
            break;
        }
    }
    assert_eq!(got, b"pong");
    assert!(fin, "the host's close reached the guest as a FIN");
    server.join().unwrap();
}

/// Without `allow_lan` the NAT refuses this computer's own addresses: a SYN to a listener
/// on 127.0.0.1 gets an RST and the listener sees no connection.
#[test]
fn nat_refuses_loopback_without_allow_lan() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut vnet = VirtualNet::new();
    vnet.enable_nat(false);
    vnet.poll(wall_ms());
    let mut replies = vnet.handle(&make_tcp_frame(STA_IP, [127, 0, 0, 1], 49154, port, 7000, 0, 0x02, &[]));
    let mut waited = 0;
    while replies.is_empty() && waited < 100 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        waited += 1;
        replies = vnet.poll(wall_ms());
    }
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0][47] & 0x04, 0x04, "RST");
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock), "no connection was made");
    assert_eq!(vnet.nat.as_ref().unwrap().stats.tcp_connects, 0);
}

