//! This utility is used to test basic network functionality of the kernel.
//!
//! It runs on a machine *other* than the one hosting the kernel, on the same layer 2 segment, and
//! plays the part of the peer the kernel talks to. It works below the operating system's own
//! network stack, building and reading raw ethernet frames, which has two consequences:
//!
//! * No address needs to be configured on the test machine. The tool answers the kernel's arp
//!   requests for `--peer-ip` itself, and with no answer the kernel cannot resolve a destination
//!   and never transmits at all.
//! * Every field the kernel puts on the wire can be checked directly, including both checksums and
//!   the frame length. An operating system drops a frame with a bad checksum before userspace sees
//!   it, so a socket based test could only ever report that nothing arrived.
//!
//! What it checks, each step printed as PASS, WARN, or FAIL:
//!
//! 1. The kernel's arp request is seen and answered.
//! 2. The kernel's outgoing udp datagrams are verified field by field: the ethernet destination is
//!    unicast, the ipv4 header checksum covers all twenty bytes, the frame carries nothing past the
//!    ip total length, the udp length agrees with the ip total length, and the udp checksum covers
//!    the datagram and its pseudo header.
//! 3. The kernel's receive path is proven alive by asking it, with arp, who owns its own address.
//!    Only packet receiving code can answer that.
//! 4. Valid datagrams are sent to the kernel, addressed to the port its own datagram came from.
//! 5. Malformed frames are sent, one per bound the parsers used to trust, and step 3 is repeated.
//!    If the kernel still answers, its receive path survived all of them.
//!
//! Run it with root or `CAP_NET_RAW`, on the interface the kernel is reachable on:
//!
//! ```text
//! sudo cargo run -p network_test -- --name eth0
//! ```
//!
//! Both kernel tasks that send (`tftp_test` and `udp_send_test` in `kernel/src/main.rs`) send four
//! payload bytes to port 69 of `--peer-ip`, which is what `--expect-bytes` and `--listen-port`
//! default to, so start this before booting the kernel, or boot the kernel again with this already
//! running.
//!
//! Note that nothing in the kernel drains the udp receive queue yet, so it holds five datagrams.
//! Keep `--probe-count` at three or fewer, otherwise the receive task blocks on a full queue and
//! the arp liveness check fails for a reason that has nothing to do with what is being tested.

#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]

use std::{
    fmt,
    net::Ipv4Addr,
    process::ExitCode,
    thread::sleep,
    time::{Duration, Instant},
};

use clap::Parser;
use rand::RngCore;

/// The command line arguments for the tool
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// Name of the network interface to use. Without it the interfaces are listed and the tool
    /// exits, unless --file is given.
    #[arg(short, long)]
    name: Option<String>,

    /// Analyse a captured pcap file instead of a live interface. Reading a file needs no privilege,
    /// so this can be run over a capture taken elsewhere, for example one produced by the qemu
    /// option `-object filter-dump,id=d0,netdev=u1,file=out.pcap`.
    #[arg(long)]
    file: Option<String>,

    /// The address the kernel uses as its source
    #[arg(long, default_value = "11.11.11.12")]
    kernel_ip: String,

    /// The address the kernel sends to. This tool answers arp requests for it, so nothing else on
    /// the segment should claim it.
    #[arg(long, default_value = "11.11.11.11")]
    peer_ip: String,

    /// The mac address this tool sends from. It must not be the address of the kernel's card.
    #[arg(long, default_value = "52:54:00:fe:dc:ba")]
    my_mac: String,

    /// The udp destination port the kernel sends to, which is the second argument of get_udp in
    /// tftp_test. No privilege is needed to watch a port, since this never opens a socket.
    #[arg(long, default_value_t = 69)]
    listen_port: u16,

    /// The payload size the kernel sends, which is the argument of send_data in tftp_test
    #[arg(long, default_value_t = 4)]
    expect_bytes: usize,

    /// How many valid datagrams to send to the kernel. The receive queue in the kernel holds five
    /// and nothing drains it, so keep this small.
    #[arg(long, default_value_t = 2)]
    probe_count: usize,

    /// Do not send the malformed frames
    #[arg(long)]
    no_fuzz: bool,

    /// Overall timeout in seconds
    #[arg(long, default_value_t = 60.0)]
    timeout: f64,

    /// Hex dump every frame received
    #[arg(short, long)]
    verbose: bool,
}

/// Six octets of ethernet address
type Mac = [u8; 6];

/// Four octets of ipv4 address
type Ip = [u8; 4];

/// The broadcast address
const BROADCAST: Mac = [0xff; 6];

/// The outcome of a single check
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    /// The kernel did the right thing
    Pass,
    /// Not wrong, but worth a look
    Warn,
    /// The kernel did the wrong thing
    Fail,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Status::Pass => write!(f, "PASS"),
            Status::Warn => write!(f, "WARN"),
            Status::Fail => write!(f, "FAIL"),
        }
    }
}

/// One named check and what it found
struct Check {
    /// What was checked
    name: &'static str,
    /// How it turned out
    status: Status,
    /// The details worth printing
    detail: String,
}

/// Where the run has got to
enum Stage {
    /// Waiting to see the kernel on the wire at all
    Learn,
    /// An arp request for the kernel's own address is outstanding
    Liveness {
        /// What to call this check in the report
        label: &'static str,
        /// When to give up waiting for the answer
        deadline: Instant,
        /// Whether the answer has come in
        answered: bool,
    },
    /// Sending valid datagrams to the kernel
    Probes {
        /// When the next one is due
        next_at: Instant,
        /// How many have gone out
        sent: usize,
    },
    /// Sending malformed frames to the kernel
    Fuzz {
        /// When the next one is due
        next_at: Instant,
        /// How many have gone out
        sent: usize,
    },
    /// Nothing left to do
    Done,
}

/// The state of the run
struct Test {
    /// Every check made so far
    checks: Vec<Check>,
    /// The kernel's mac address, learned from frames it sent
    kernel_mac: Option<Mac>,
    /// The source port of the kernel's datagram, so replies can be addressed back
    kernel_port: Option<u16>,
    /// How many datagrams were received from the kernel
    from_kernel: usize,
    /// Whether the kernel's own arp request has been answered
    arp_answered: bool,
    /// Whether the source address of the kernel's arp request has been checked. The defect it looks
    /// for is constant, so reporting it once is enough.
    arp_source_checked: bool,
    /// Whether the checks are running over a capture file rather than a live interface
    file_mode: bool,
    /// The malformed frames, built once the kernel's address is known
    fuzz: Vec<(String, Vec<u8>)>,
    /// How far the run has got
    stage: Stage,
}

impl Test {
    /// Build a run with nothing checked yet
    fn new(fuzz: Vec<(String, Vec<u8>)>) -> Self {
        Self {
            checks: Vec::new(),
            kernel_mac: None,
            kernel_port: None,
            from_kernel: 0,
            arp_answered: false,
            arp_source_checked: false,
            file_mode: false,
            fuzz,
            stage: Stage::Learn,
        }
    }

    /// Record a check and print it as it happens
    fn record(&mut self, status: Status, name: &'static str, detail: String) {
        println!("{status:<4} {name:<34} {detail}");
        self.checks.push(Check {
            name,
            status,
            detail,
        });
    }

    /// The worst status recorded so far
    fn worst(&self) -> Status {
        if self.checks.iter().any(|c| c.status == Status::Fail) {
            Status::Fail
        } else if self.checks.iter().any(|c| c.status == Status::Warn) {
            Status::Warn
        } else {
            Status::Pass
        }
    }
}

/// Parse a mac address written with either colon or dash separators
fn parse_mac(text: &str) -> Result<Mac, String> {
    let parts: Vec<&str> = text.split([':', '-']).collect();
    if parts.len() != 6 {
        return Err(format!("{text} is not six octets"));
    }
    let mut mac = [0u8; 6];
    for (slot, part) in mac.iter_mut().zip(parts) {
        *slot = u8::from_str_radix(part, 16).map_err(|e| format!("{text}: {e}"))?;
    }
    Ok(mac)
}

/// Parse a dotted quad ipv4 address
fn parse_ip(text: &str) -> Result<Ip, String> {
    text.parse::<Ipv4Addr>()
        .map(|a| a.octets())
        .map_err(|e| format!("{text}: {e}"))
}

/// Format a mac address the way people expect to read one
fn show_mac(mac: &Mac) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Format an ipv4 address
fn show_ip(ip: &Ip) -> String {
    Ipv4Addr::from(*ip).to_string()
}

/// The one's complement sum of the 16 bit big endian words of a block
///
/// Deliberately written as an index loop rather than the chunked form the kernel uses, so that the
/// two implementations agreeing says something about the kernel's version.
fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u32::from(data[i]) << 8;
        sum += u32::from(data[i + 1]);
        i += 2;
    }
    if i < data.len() {
        // A trailing odd byte is padded with a zero, as RFC 1071 requires.
        sum += u32::from(data[i]) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Wrap an ethernet header around a payload
fn ethernet(destination: &Mac, source: &Mac, ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend_from_slice(destination);
    frame.extend_from_slice(source);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Build an arp frame. A request leaves the target hardware address zero.
fn arp(
    operation: u16,
    sender_mac: &Mac,
    sender_ip: &Ip,
    target_mac: &Mac,
    target_ip: &Ip,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&0x0800u16.to_be_bytes());
    body.push(6);
    body.push(4);
    body.extend_from_slice(&operation.to_be_bytes());
    body.extend_from_slice(sender_mac);
    body.extend_from_slice(sender_ip);
    body.extend_from_slice(target_mac);
    body.extend_from_slice(target_ip);
    ethernet(target_mac, sender_mac, 0x0806, &body)
}

/// Assemble an ipv4 header around `upper_len` bytes of transport header and payload
fn ipv4(source: &Ip, destination: &Ip, upper_len: usize, header_checksum: u16) -> Vec<u8> {
    let mut h = vec![0u8; 20];
    h[0] = 0x45;
    h[2..4].copy_from_slice(&((20 + upper_len) as u16).to_be_bytes());
    h[8] = 64;
    h[9] = 17;
    h[10..12].copy_from_slice(&header_checksum.to_be_bytes());
    h[12..16].copy_from_slice(source);
    h[16..20].copy_from_slice(destination);
    h
}

/// Build a udp header and payload, with the caller choosing the checksum field
fn build_udp(
    source_port: u16,
    destination_port: u16,
    payload: &[u8],
    checksum_field: u16,
) -> Vec<u8> {
    let length = (8 + payload.len()) as u16;
    let mut udp = Vec::with_capacity(length as usize);
    udp.extend_from_slice(&source_port.to_be_bytes());
    udp.extend_from_slice(&destination_port.to_be_bytes());
    udp.extend_from_slice(&length.to_be_bytes());
    udp.extend_from_slice(&checksum_field.to_be_bytes());
    udp.extend_from_slice(payload);
    udp
}

/// The udp checksum of a datagram over its pseudo header, mapped away from zero
fn pseudo_checksum(source_ip: &Ip, destination_ip: &Ip, udp: &[u8]) -> u16 {
    let mut sum = Vec::with_capacity(12 + udp.len());
    sum.extend_from_slice(source_ip);
    sum.extend_from_slice(destination_ip);
    sum.extend_from_slice(&[0, 17]);
    sum.extend_from_slice(&(udp.len() as u16).to_be_bytes());
    sum.extend_from_slice(udp);
    let c = checksum(&sum);
    if c == 0 {
        0xffff
    } else {
        c
    }
}

/// Build a correct udp frame, computing both checksums the way the kernel should
fn udp_frame(
    source_mac: &Mac,
    destination_mac: &Mac,
    source_ip: &Ip,
    destination_ip: &Ip,
    source_port: u16,
    destination_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut udp = build_udp(source_port, destination_port, payload, 0);
    let c = pseudo_checksum(source_ip, destination_ip, &udp);
    udp[6..8].copy_from_slice(&c.to_be_bytes());
    let mut packet = ipv4(source_ip, destination_ip, udp.len(), 0);
    let c = checksum(&packet);
    packet[10..12].copy_from_slice(&c.to_be_bytes());
    packet.extend_from_slice(&udp);
    ethernet(destination_mac, source_mac, 0x0800, &packet)
}

/// One malformed frame per bound the kernel's parsers used to trust
fn fuzz_frames(
    source_mac: &Mac,
    destination_mac: &Mac,
    src: &Ip,
    dst: &Ip,
) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();

    // An ipv4 header whose total length is below its own header length. Subtracting the two used to
    // underflow and then index out of bounds.
    for (label, total) in [("zero", 0u16), ("below the header", 8)] {
        let mut p = vec![0u8; 20];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&total.to_be_bytes());
        p[9] = 17;
        out.push((
            format!("ip total length {label}"),
            ethernet(destination_mac, source_mac, 0x0800, &p),
        ));
    }

    // IHL 15 on a long buffer, which used to run off the end of the ten entry options array.
    for (label, fill) in [("zeroes", 0u8), ("ones", 0xff)] {
        let mut p = vec![fill; 200];
        p[0] = 0x4f;
        p[9] = 17;
        out.push((
            format!("ihl 15 over 200 bytes of {label}"),
            ethernet(destination_mac, source_mac, 0x0800, &p),
        ));
    }

    // A wrong version nibble, and header lengths too small to hold a header.
    for (label, first) in [("ihl 0", 0x40u8), ("ihl 4", 0x44), ("version 6", 0x65)] {
        let mut p = vec![0u8; 24];
        p[0] = first;
        p[9] = 17;
        out.push((
            format!("ip header with {label}"),
            ethernet(destination_mac, source_mac, 0x0800, &p),
        ));
    }

    // A udp length field shorter than the udp header, and one longer than the frame.
    for (label, length) in [
        ("shorter than its header", 4u16),
        ("longer than the frame", 0xffff),
    ] {
        let mut udp = vec![0u8, 1, 0, 2];
        udp.extend_from_slice(&length.to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.push(9);
        let mut p = ipv4(src, dst, udp.len(), 0);
        let c = checksum(&p);
        p[10..12].copy_from_slice(&c.to_be_bytes());
        p.extend_from_slice(&udp);
        out.push((
            format!("udp length {label}"),
            ethernet(destination_mac, source_mac, 0x0800, &p),
        ));
    }

    // An ipv4 packet with a good header but a bad payload checksum, which must be dropped rather
    // than delivered.
    let mut udp = build_udp(1, 2, b"nope", 0);
    udp[6..8].copy_from_slice(&0x1234u16.to_be_bytes());
    let mut p = ipv4(src, dst, udp.len(), 0);
    let c = checksum(&p);
    p[10..12].copy_from_slice(&c.to_be_bytes());
    p.extend_from_slice(&udp);
    out.push((
        "correct ip header, wrong udp checksum".to_string(),
        ethernet(destination_mac, source_mac, 0x0800, &p),
    ));

    // A packet whose ipv4 header checksum does not add up, which must also be dropped.
    let mut p = udp_frame(
        source_mac,
        destination_mac,
        src,
        dst,
        1,
        2,
        b"corrupting the header checksum below",
    );
    p[24] ^= 0xff;
    out.push(("bad ipv4 header checksum".to_string(), p));

    // Arp claiming addresses 255 octets long, and arp claiming addresses zero octets long. These
    // go to the broadcast address because they are announcing a fake host, not asking the kernel
    // for anything.
    for (label, hlen, plen) in [
        ("255 byte addresses", 255u8, 255u8),
        ("zero length addresses", 0u8, 0u8),
    ] {
        let mut body = vec![0u8, 1, 8, 0, 0, 1, hlen, plen];
        body.extend_from_slice(&[1, 2, 3]);
        out.push((
            format!("arp with {label}"),
            ethernet(&BROADCAST, source_mac, 0x0806, &body),
        ));
    }

    // A frame too short to hold an ethernet header at all.
    out.push((
        "frame shorter than an ethernet header".to_string(),
        vec![0x08, 0x00, 0x2b],
    ));

    // A datagram cut in the middle of the udp header, with a header that is otherwise correct.
    let mut p = ipv4(src, dst, 6, 0);
    let c = checksum(&p);
    p[10..12].copy_from_slice(&c.to_be_bytes());
    p.extend_from_slice(&[0, 1, 0, 2, 0, 12]);
    out.push((
        "udp truncated inside its header".to_string(),
        ethernet(destination_mac, source_mac, 0x0800, &p),
    ));

    out
}

/// The octets of a frame, as a mac address
fn mac_at(frame: &[u8], at: usize) -> Mac {
    [
        frame[at],
        frame[at + 1],
        frame[at + 2],
        frame[at + 3],
        frame[at + 4],
        frame[at + 5],
    ]
}

/// The octets of a frame, as an ipv4 address
fn ip_at(frame: &[u8], at: usize) -> Ip {
    [frame[at], frame[at + 1], frame[at + 2], frame[at + 3]]
}

/// Check one received frame from the kernel, recording every check that applied to it
fn verify(frame: &[u8], args: &Args, kernel_ip: &Ip, peer_ip: &Ip, test: &mut Test) {
    let body = &frame[14..];

    // Arp being resolved is worth nothing if the result is thrown away, and the failure mode is
    // sending every "unicast" frame to the broadcast address.
    let destination = mac_at(frame, 0);
    if destination[0] & 1 == 1 {
        test.record(
            Status::Fail,
            "ethernet destination unicast",
            format!("went to the group address {}", show_mac(&destination)),
        );
    } else {
        test.record(
            Status::Pass,
            "ethernet destination unicast",
            show_mac(&destination),
        );
    }

    if body.len() < 20 {
        test.record(
            Status::Fail,
            "ipv4 header present",
            format!("only {} bytes after the ethernet header", body.len()),
        );
        return;
    }
    let version = body[0] >> 4;
    let ihl = usize::from(body[0] & 0x0f);
    let total = u16::from_be_bytes([body[2], body[3]]) as usize;
    let protocol = body[9];
    let source = ip_at(body, 12);
    let target = ip_at(body, 16);

    test.record(
        if version == 4 && (5..=15).contains(&ihl) {
            Status::Pass
        } else {
            Status::Fail
        },
        "ipv4 version and header length",
        format!("version {version}, ihl {ihl}"),
    );

    let header_len = ihl * 4;
    if body.len() < header_len {
        test.record(
            Status::Fail,
            "ipv4 header fits the frame",
            format!("header claims {header_len} bytes, frame has {}", body.len()),
        );
        return;
    }
    // Summing the header including its own checksum field leaves zero only when the sender covered
    // every byte of it, source and destination addresses included.
    let residual = checksum(&body[..header_len]);
    test.record(
        if residual == 0 {
            Status::Pass
        } else {
            Status::Fail
        },
        "ipv4 header checksum",
        if residual == 0 {
            format!(
                "{:#06x} sums the whole header to zero",
                u16::from_be_bytes([body[10], body[11]])
            )
        } else {
            "recomputing leaves a non zero residual, so a validating receiver drops the packet"
                .to_string()
        },
    );

    test.record(
        if source == *kernel_ip && target == *peer_ip {
            Status::Pass
        } else {
            Status::Fail
        },
        "ipv4 addresses",
        format!("{} -> {}", show_ip(&source), show_ip(&target)),
    );

    // A frame longer than the ethernet header plus the ip total length carries bytes that are not
    // part of the packet. Padding is legitimate below the 60 byte ethernet minimum, so exactly four
    // extra bytes on a frame that needed no padding is the signature of a second frame checksum.
    let expected = 14 + total;
    if frame.len() < expected {
        test.record(
            Status::Fail,
            "frame holds the ip total length",
            format!("frame is {}, the header claims {expected}", frame.len()),
        );
    } else if frame.len() > expected {
        let extra = frame.len() - expected;
        let duplicated = extra == 4 && expected >= 60;
        test.record(
            if duplicated {
                Status::Fail
            } else {
                Status::Warn
            },
            "nothing past the ip total length",
            format!(
                "{extra} byte(s) past it{}",
                if duplicated {
                    ", which is what a second frame checksum looks like"
                } else {
                    " (ethernet pads short frames)"
                }
            ),
        );
    } else {
        test.record(
            Status::Pass,
            "nothing past the ip total length",
            format!("exactly {expected} bytes"),
        );
    }

    if protocol != 17 {
        test.record(
            Status::Fail,
            "ip protocol is udp",
            format!("protocol {protocol}"),
        );
        return;
    }
    if body.len() < header_len + 8 {
        test.record(
            Status::Fail,
            "udp header present",
            "datagram ends inside the udp header".to_string(),
        );
        return;
    }

    let udp = &body[header_len..];
    let source_port = u16::from_be_bytes([udp[0], udp[1]]);
    let destination_port = u16::from_be_bytes([udp[2], udp[3]]);
    let udp_length = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    let udp_checksum = u16::from_be_bytes([udp[6], udp[7]]);
    test.kernel_port = Some(source_port);

    test.record(
        if destination_port == args.listen_port {
            Status::Pass
        } else {
            Status::Warn
        },
        "udp destination port",
        format!(
            "{source_port} -> {destination_port}, expected {destination}",
            destination = args.listen_port
        ),
    );

    // The udp length must fit inside the ip payload and describe it exactly.
    let ip_payload = total.saturating_sub(header_len);
    test.record(
        if udp_length == ip_payload {
            Status::Pass
        } else {
            Status::Fail
        },
        "udp length matches ip total",
        format!("udp says {udp_length}, ip payload is {ip_payload}"),
    );

    if udp_checksum == 0 {
        test.record(
            Status::Warn,
            "udp checksum computed",
            "left at zero, which on ipv4 means the sender did not compute one".to_string(),
        );
    } else {
        let span = udp_length.min(udp.len());
        let mut sum = Vec::with_capacity(12 + span);
        sum.extend_from_slice(&source);
        sum.extend_from_slice(&target);
        sum.extend_from_slice(&[0, 17]);
        sum.extend_from_slice(&(udp_length as u16).to_be_bytes());
        sum.extend_from_slice(&udp[..span]);
        let residual = checksum(&sum);
        test.record(
            if residual == 0 {
                Status::Pass
            } else {
                Status::Fail
            },
            "udp checksum over pseudo header",
            if residual == 0 {
                format!("{udp_checksum:#06x} covers the datagram and its pseudo header")
            } else {
                format!("{udp_checksum:#06x} does not match, recomputing leaves {residual:#06x}")
            },
        );
    }

    // Payload length is where the receive side truncation bugs show up: four bytes short means the
    // parser subtracted a frame checksum the device had already stripped.
    let declared = udp_length.saturating_sub(8);
    let present = udp.len().saturating_sub(8);
    test.record(
        if declared == args.expect_bytes && present >= declared {
            Status::Pass
        } else {
            Status::Fail
        },
        "payload length",
        format!(
            "{declared} payload byte(s) declared, {present} in the frame, expected {}",
            args.expect_bytes
        ),
    );
}

/// Check an arp request the kernel sent for our address.
///
/// The ethernet source has to be the card's real address and has to agree with the one the request
/// announces, because a peer unicasts its reply to the ethernet source. A request sent from an all
/// zero source address gets a reply that the sender's own receive filtering then throws away, which
/// looks exactly like nobody answering.
fn verify_arp_request(frame: &[u8], test: &mut Test) {
    if test.arp_source_checked {
        return;
    }
    test.arp_source_checked = true;
    let ethernet_source = mac_at(frame, 6);
    let announced = mac_at(frame, 22);
    if ethernet_source == [0; 6] {
        test.record(
            Status::Fail,
            "arp request has a real source address",
            format!(
                "ethernet source is all zeroes while the request announces {}, so the reply is sent to nobody and will be filtered",
                show_mac(&announced)
            ),
        );
    } else if ethernet_source != announced {
        test.record(
            Status::Warn,
            "arp request has a real source address",
            format!(
                "ethernet source {} but the request announces {}",
                show_mac(&ethernet_source),
                show_mac(&announced)
            ),
        );
    } else {
        test.record(
            Status::Pass,
            "arp request has a real source address",
            show_mac(&ethernet_source),
        );
    }
}

/// Answer an arp request the kernel sent for our address
fn handle_arp<C: Pcap>(
    capture: &mut C,
    test: &mut Test,
    frame: &[u8],
    my_mac: &Mac,
    kernel_ip: &Ip,
    peer_ip: &Ip,
) {
    let operation = u16::from_be_bytes([frame[20], frame[21]]);
    let sender_mac = mac_at(frame, 22);
    let sender_ip = ip_at(frame, 28);
    let target_mac = mac_at(frame, 32);
    let target_ip = ip_at(frame, 38);

    if sender_ip == *kernel_ip {
        test.kernel_mac = Some(sender_mac);
    }

    if operation == 1 && sender_ip == *kernel_ip && target_ip == *peer_ip {
        verify_arp_request(frame, test);
        let answered = capture
            .send(arp(2, my_mac, peer_ip, &sender_mac, kernel_ip))
            .is_ok();
        if answered && !test.arp_answered {
            test.arp_answered = true;
            test.record(
                Status::Pass,
                "answered kernel arp request",
                format!(
                    "told {} that {} is at {}",
                    show_ip(kernel_ip),
                    show_ip(peer_ip),
                    show_mac(my_mac)
                ),
            );
        }
    } else if operation == 2 && sender_ip == *kernel_ip {
        // The kernel can only answer this if its receive path ran, so it doubles as a liveness and
        // a panic detector. A reply must also come back to us unicast, not to everybody.
        let pending = match &test.stage {
            Stage::Liveness {
                label, answered, ..
            } => {
                if *answered {
                    None
                } else {
                    Some(*label)
                }
            }
            _ => None,
        };
        if let Some(label) = pending {
            if let Stage::Liveness { answered, .. } = &mut test.stage {
                *answered = true;
            }
            let unicast = target_mac == *my_mac;
            test.record(
                if unicast { Status::Pass } else { Status::Warn },
                label,
                format!(
                    "kernel answered by arp at {}{}, sender {} / {}",
                    show_mac(&sender_mac),
                    if unicast {
                        ", replied unicast"
                    } else {
                        ", but did not reply unicast"
                    },
                    show_ip(&sender_ip),
                    if target_ip == *peer_ip {
                        "target correct".to_string()
                    } else {
                        format!("target {} wrong", show_ip(&target_ip))
                    }
                ),
            );
        }
    }
}

/// Handle one frame from the wire, whatever stage the run is in
fn handle_frame<C: Pcap>(
    capture: &mut C,
    test: &mut Test,
    args: &Args,
    frame: &[u8],
    my_mac: &Mac,
    kernel_ip: &Ip,
    peer_ip: &Ip,
) {
    if frame.len() >= 42 && u16::from_be_bytes([frame[12], frame[13]]) == 0x0806 {
        handle_arp(capture, test, frame, my_mac, kernel_ip, peer_ip);
        return;
    }
    if frame.len() < 34 || u16::from_be_bytes([frame[12], frame[13]]) != 0x0800 {
        return;
    }
    if ip_at(frame, 26) != *kernel_ip {
        return;
    }
    // Any frame from the kernel identifies it, not just its arp request. Learning the address here
    // too means a tool started part way through the sequence is not stuck waiting for a request it
    // has already missed.
    test.kernel_mac = Some(mac_at(frame, 6));
    test.from_kernel += 1;
    verify(frame, args, kernel_ip, peer_ip, test);
}

/// Ask the kernel who owns its own address, which only its receive path can answer
fn liveness_request(my_mac: &Mac, peer_ip: &Ip, kernel_ip: &Ip) -> Vec<u8> {
    arp(1, my_mac, peer_ip, &BROADCAST, kernel_ip)
}

/// Send the liveness request and return the stage that waits for it
fn start_liveness<C: Pcap>(
    capture: &mut C,
    test: &mut Test,
    label: &'static str,
    my_mac: &Mac,
    peer_ip: &Ip,
    kernel_ip: &Ip,
) -> Stage {
    if test.kernel_mac.is_none() {
        return Stage::Done;
    }
    if capture
        .send(liveness_request(my_mac, peer_ip, kernel_ip))
        .is_ok()
    {
        Stage::Liveness {
            label,
            deadline: Instant::now() + Duration::from_secs(4),
            answered: false,
        }
    } else {
        test.record(
            Status::Fail,
            label,
            "could not put the arp request on the wire".to_string(),
        );
        Stage::Done
    }
}

/// Walk the stages of the test as time allows
fn advance<C: Pcap>(
    capture: &mut C,
    test: &mut Test,
    args: &Args,
    my_mac: &Mac,
    kernel_ip: &Ip,
    peer_ip: &Ip,
) {
    let now = Instant::now();

    // Nothing can be aimed at the kernel until its address is known.
    if matches!(test.stage, Stage::Learn) {
        if test.kernel_mac.is_some() {
            test.stage = start_liveness(
                capture,
                test,
                "alive before bad frames",
                my_mac,
                peer_ip,
                kernel_ip,
            );
        }
        return;
    }

    match std::mem::replace(&mut test.stage, Stage::Done) {
        Stage::Liveness {
            label,
            deadline,
            answered,
        } => {
            if !answered && now < deadline {
                test.stage = Stage::Liveness {
                    label,
                    deadline,
                    answered,
                };
                return;
            }
            if !answered {
                test.record(
                    Status::Fail,
                    label,
                    "no arp reply. For the check that follows the bad frames this means the receive task is wedged or the kernel panicked, so read serial.log".to_string(),
                );
            }
            test.stage = Stage::Probes {
                next_at: now,
                sent: 0,
            };
        }
        Stage::Probes { next_at, sent } => {
            if now < next_at {
                test.stage = Stage::Probes { next_at, sent };
                return;
            }
            if sent >= args.probe_count {
                test.record(
                    Status::Pass,
                    "valid datagrams sent to kernel",
                    format!(
                        "{sent} to {} port {}",
                        show_ip(kernel_ip),
                        test.kernel_port.unwrap_or(args.listen_port)
                    ),
                );
                test.stage = next_after_probes(capture, test, my_mac, kernel_ip, peer_ip, now);
                return;
            }
            let destination_mac = test.kernel_mac.unwrap_or(BROADCAST);
            let mut payload = vec![0u8; 8];
            rand::rng().fill_bytes(&mut payload);
            let frame = udp_frame(
                my_mac,
                &destination_mac,
                peer_ip,
                kernel_ip,
                4096 + u16::try_from(sent).unwrap_or(0),
                test.kernel_port.unwrap_or(args.listen_port),
                &payload,
            );
            let _ = capture.send(frame);
            test.stage = Stage::Probes {
                next_at: now + Duration::from_millis(400),
                sent: sent + 1,
            };
        }
        Stage::Fuzz { next_at, sent } => {
            if now < next_at {
                test.stage = Stage::Fuzz { next_at, sent };
                return;
            }
            if sent >= test.fuzz.len() {
                test.record(
                    Status::Pass,
                    "bad frames sent to kernel",
                    format!("{} frames, none of which should get a reply", sent),
                );
                test.stage = start_liveness(
                    capture,
                    test,
                    "alive after bad frames",
                    my_mac,
                    peer_ip,
                    kernel_ip,
                );
                return;
            }
            let (label, frame) = test.fuzz[sent].clone();
            if capture.send(frame).is_ok() {
                println!("     sent bad frame: {label}");
            }
            test.stage = Stage::Fuzz {
                next_at: now + Duration::from_millis(150),
                sent: sent + 1,
            };
        }
        other => test.stage = other,
    }
}

/// Decide what follows the valid datagrams, which is the fuzzing unless it was turned off
fn next_after_probes<C: Pcap>(
    capture: &mut C,
    test: &mut Test,
    my_mac: &Mac,
    kernel_ip: &Ip,
    peer_ip: &Ip,
    now: Instant,
) -> Stage {
    if !test.fuzz.is_empty() {
        return Stage::Fuzz {
            next_at: now + Duration::from_millis(500),
            sent: 0,
        };
    }
    test.record(
        Status::Warn,
        "bad frames skipped",
        "--no-fuzz given, so receive path robustness was not tested".to_string(),
    );
    start_liveness(
        capture,
        test,
        "alive after bad frames",
        my_mac,
        peer_ip,
        kernel_ip,
    )
}

/// Print the closing summary and the verdict
fn report(test: &mut Test, args: &Args, kernel_ip: &Ip, started: Instant) {
    if test.from_kernel == 0 {
        test.record(
            Status::Fail,
            "kernel transmitted at all",
            format!(
                "nothing was seen from {} in {}",
                show_ip(kernel_ip),
                if test.file_mode {
                    "the capture".to_string()
                } else {
                    format!("{:.0}s", args.timeout)
                }
            ),
        );
    }
    println!(
        "\n=== {} checks in {:.1}s ===",
        test.checks.len(),
        started.elapsed().as_secs_f64()
    );
    for status in [Status::Fail, Status::Warn, Status::Pass] {
        let rows: Vec<&Check> = test.checks.iter().filter(|c| c.status == status).collect();
        if rows.is_empty() {
            continue;
        }
        println!("{status}: {}", rows.len());
        for c in rows {
            println!("   {:<34} {}", c.name, c.detail);
        }
    }
    println!(
        "\ndatagrams from the kernel: {}, arp answers sent to it: {}",
        test.from_kernel,
        usize::from(test.arp_answered)
    );
    match test.worst() {
        Status::Pass => println!("RESULT: PASS"),
        Status::Warn => println!("RESULT: PASS WITH WARNINGS"),
        Status::Fail => println!("RESULT: FAIL"),
    }
    if test.from_kernel == 0 {
        if test.file_mode {
            println!("\nThe capture holds no ipv4 traffic from the kernel. Most likely causes:");
            println!(
                "  * the kernel's arp request was never answered, so it never resolved a peer"
            );
            println!("  * the capture was taken before the kernel reached its network test");
            println!("  * the frames were dropped for a bad checksum before reaching the peer");
        } else {
            println!("\nNothing arrived from the kernel. Most likely causes, in order:");
            println!(
                "  * the kernel booted before this tool ran, and has already sent its one datagram"
            );
            println!(
                "  * this machine is not on the same layer 2 segment as the guest's tap or bridge"
            );
            println!("  * nobody answered the kernel's arp request, so it never transmitted");
            println!(
                "  * the frames were dropped for a bad checksum before userspace could see them"
            );
        }
    }
}

/// A sink for frames when analysing a file, where nothing can be transmitted
struct NoCapture;

impl Pcap for NoCapture {
    fn send(&mut self, _frame: Vec<u8>) -> Result<(), ()> {
        Err(())
    }
}

/// Run the checks over a previously captured file instead of a live interface
fn analyse_file(path: &str, args: &Args, my_mac: &Mac, kernel_ip: &Ip, peer_ip: &Ip) -> ExitCode {
    let mut capture = match pcap::Capture::from_file(path) {
        Ok(c) => c,
        Err(e) => return fail(&format!("could not read {path}: {e}")),
    };
    let mut sink = NoCapture;
    let mut test = Test::new(Vec::new());
    test.file_mode = true;
    let started = Instant::now();
    let mut frames = 0usize;

    println!("analysing {path}");
    // The packet borrows the capture, so the frame is copied out within the statement. A
    // `while let` would extend that borrow across the body that uses it.
    #[allow(clippy::while_let_loop)]
    loop {
        let frame = match capture.next_packet() {
            Ok(packet) => packet.data.to_vec(),
            Err(_) => break,
        };
        frames += 1;
        if args.verbose {
            println!("rx {:>4} bytes {:02x?}", frame.len(), frame);
        }
        handle_frame(
            &mut sink, &mut test, args, &frame, my_mac, kernel_ip, peer_ip,
        );
    }
    println!("\n{frames} frames read from the capture");
    println!(
        "This is a file analysis: nothing was sent, so the liveness checks are not part of it."
    );
    report(&mut test, args, kernel_ip, started);
    match test.worst() {
        Status::Fail => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    }
}

/// Report a startup problem and stop
fn fail(message: &str) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args = Args::parse();
    let kernel_ip = match parse_ip(&args.kernel_ip) {
        Ok(ip) => ip,
        Err(e) => return fail(&format!("bad --kernel-ip: {e}")),
    };
    let peer_ip = match parse_ip(&args.peer_ip) {
        Ok(ip) => ip,
        Err(e) => return fail(&format!("bad --peer-ip: {e}")),
    };
    let my_mac = match parse_mac(&args.my_mac) {
        Ok(mac) => mac,
        Err(e) => return fail(&format!("bad --my-mac: {e}")),
    };

    // A file analysis reads no interface, so it must not be gated behind the device list:
    // enumerating devices opens a raw socket and needs root or CAP_NET_RAW, which --file exists
    // to avoid.
    if let Some(path) = args.file.clone() {
        return analyse_file(&path, &args, &my_mac, &kernel_ip, &peer_ip);
    }

    let devices = match pcap::Device::list() {
        Ok(d) => d,
        Err(e) => {
            return fail(&format!(
                "could not list devices: {e} (this tool needs root or CAP_NET_RAW)"
            ))
        }
    };

    let Some(name) = args.name.clone() else {
        println!("No --name given, interfaces on this machine:");
        for d in devices {
            println!("\t{d:?}");
        }
        println!("\nRerun with --name <interface>, on the segment the kernel is on.");
        return ExitCode::SUCCESS;
    };

    let Some(device) = devices.into_iter().find(|d| d.name == name) else {
        return fail(&format!("no interface named {name} on this machine"));
    };

    let mut capture = match device.open().and_then(|c| c.setnonblock()) {
        Ok(c) => c,
        Err(e) => return fail(&format!("could not use {name}: {e}")),
    };

    // The malformed frames need the kernel's address to be aimed at it, and that is not known yet,
    // so they are built as a second pass when the kernel first shows up on the wire.
    let mut test = Test::new(Vec::new());
    let started = Instant::now();
    let timeout = Duration::from_secs_f64(args.timeout);

    println!(
        "this machine: {} / {}",
        show_mac(&my_mac),
        show_ip(&peer_ip)
    );
    println!(
        "expecting udp from {} to port {} carrying {} payload bytes",
        show_ip(&kernel_ip),
        args.listen_port,
        args.expect_bytes
    );
    println!(
        "boot the kernel now if it is already up this may have missed its datagram; timeout {}\n",
        args.timeout
    );

    loop {
        // Drain whatever the capture is holding. The packet borrows the capture, so the frame is
        // copied into an owned buffer within the same statement, and this cannot be written as a
        // `while let` because the scrutinee temporary would then hold the capture borrow across the
        // body that hands the frame to the handlers.
        #[allow(clippy::while_let_loop)]
        loop {
            let frame = match capture.next_packet() {
                Ok(packet) => packet.data.to_vec(),
                Err(_) => break,
            };
            if args.verbose {
                println!("rx {:>4} bytes {:02x?}", frame.len(), frame);
            }
            if test.fuzz.is_empty() && !args.no_fuzz {
                if let Some(destination) = test.kernel_mac {
                    test.fuzz = fuzz_frames(&my_mac, &destination, &peer_ip, &kernel_ip);
                }
            }
            handle_frame(
                &mut capture,
                &mut test,
                &args,
                &frame,
                &my_mac,
                &kernel_ip,
                &peer_ip,
            );
        }

        advance(
            &mut capture,
            &mut test,
            &args,
            &my_mac,
            &kernel_ip,
            &peer_ip,
        );

        if matches!(test.stage, Stage::Done) || started.elapsed() > timeout {
            report(&mut test, &args, &kernel_ip, started);
            return match test.worst() {
                Status::Fail => ExitCode::FAILURE,
                _ => ExitCode::SUCCESS,
            };
        }
        sleep(Duration::from_millis(1));
    }
}

/// The subset of the capture this tool needs, so the helpers do not name a capture type
trait Pcap {
    /// Put a frame on the wire
    fn send(&mut self, frame: Vec<u8>) -> Result<(), ()>;
}

impl Pcap for pcap::Capture<pcap::Active> {
    fn send(&mut self, frame: Vec<u8>) -> Result<(), ()> {
        self.sendpacket(frame).map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A capture stand-in that records what would have gone on the wire
    struct MockPcap {
        /// Every frame handed to send
        sent: Vec<Vec<u8>>,
    }

    impl Pcap for MockPcap {
        fn send(&mut self, frame: Vec<u8>) -> Result<(), ()> {
            self.sent.push(frame);
            Ok(())
        }
    }

    impl MockPcap {
        /// Build an empty capture
        fn new() -> Self {
            Self { sent: Vec::new() }
        }

        /// The arp operation of the last frame sent, if any was sent
        fn last_arp_operation(&self) -> Option<u16> {
            let frame = self.sent.last()?;
            if frame.len() < 42 || u16::from_be_bytes([frame[12], frame[13]]) != 0x0806 {
                return None;
            }
            Some(u16::from_be_bytes([frame[20], frame[21]]))
        }
    }

    /// Arguments that do not touch a device, for the checks that need them
    fn args() -> Args {
        Args {
            name: None,
            file: None,
            kernel_ip: "11.11.11.12".to_string(),
            peer_ip: "11.11.11.11".to_string(),
            my_mac: "52:54:00:12:34:56".to_string(),
            listen_port: 69,
            expect_bytes: 4,
            probe_count: 0,
            no_fuzz: true,
            timeout: 1.0,
            verbose: false,
        }
    }

    /// The kernel and peer addresses used by the tests
    fn addresses() -> (Ip, Ip) {
        (
            parse_ip("11.11.11.12").unwrap(),
            parse_ip("11.11.11.11").unwrap(),
        )
    }

    /// Run the checks over a frame and return the worst status recorded
    fn run(args: &Args, frame: &[u8]) -> (Status, Vec<(&'static str, Status)>) {
        let (kernel_ip, peer_ip) = addresses();
        let mut test = Test::new(Vec::new());
        verify(frame, args, &kernel_ip, &peer_ip, &mut test);
        let outcomes = test
            .checks
            .iter()
            .map(|c| (c.name, c.status))
            .collect::<Vec<_>>();
        (test.worst(), outcomes)
    }

    /// A frame from the kernel to the peer, as the kernel should build it
    fn frame(payload: &[u8]) -> Vec<u8> {
        let (kernel_ip, peer_ip) = addresses();
        udp_frame(
            &parse_mac("52:54:00:aa:bb:cc").unwrap(),
            &parse_mac("52:54:00:12:34:56").unwrap(),
            &kernel_ip,
            &peer_ip,
            49152,
            69,
            payload,
        )
    }

    #[test]
    fn checksum_matches_a_known_packet() {
        // A published ipv4 header vector: with the checksum field zeroed the header must come out
        // at 0xb861, and summing it back in must leave zero.
        let mut header: [u8; 20] = [
            0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8,
            0x00, 0x01, 0xc0, 0xa8, 0x00, 0xc7,
        ];
        let c = checksum(&header);
        assert_eq!(c, 0xb861);
        header[10..12].copy_from_slice(&c.to_be_bytes());
        assert_eq!(checksum(&header), 0);
    }

    #[test]
    fn a_correct_datagram_passes_every_check() {
        let args = args();
        let (worst, outcomes) = run(&args, &frame(b"1234"));
        assert_eq!(worst, Status::Pass, "outcomes: {outcomes:?}");
        assert!(outcomes.len() >= 9, "expected the full set of checks");
    }

    #[test]
    fn a_second_frame_checksum_is_reported() {
        let mut args = args();
        // Long enough that ethernet padding cannot excuse the extra bytes.
        let payload = vec![b'x'; 60];
        args.expect_bytes = payload.len();
        let mut good = frame(&payload);
        assert_eq!(run(&args, &good).0, Status::Pass);
        good.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let (worst, outcomes) = run(&args, &good);
        assert_eq!(worst, Status::Fail);
        assert!(
            outcomes
                .iter()
                .any(|(name, status)| *name == "nothing past the ip total length"
                    && *status == Status::Fail),
            "outcomes: {outcomes:?}"
        );
    }

    #[test]
    fn a_broadcast_destination_is_reported() {
        let mut f = frame(b"1234");
        f[0..6].copy_from_slice(&BROADCAST);
        let (worst, outcomes) = run(&args(), &f);
        assert_eq!(worst, Status::Fail, "outcomes: {outcomes:?}");
    }

    #[test]
    fn a_bad_header_checksum_is_reported() {
        let mut f = frame(b"1234");
        f[24] ^= 0xff;
        let (worst, outcomes) = run(&args(), &f);
        assert_eq!(worst, Status::Fail, "outcomes: {outcomes:?}");
    }

    #[test]
    fn a_missing_udp_checksum_is_a_warning_not_a_failure() {
        let (kernel_ip, peer_ip) = addresses();
        let udp = build_udp(49152, 69, b"1234", 0);
        let mut packet = ipv4(&kernel_ip, &peer_ip, udp.len(), 0);
        let c = checksum(&packet);
        packet[10..12].copy_from_slice(&c.to_be_bytes());
        packet.extend_from_slice(&udp);
        let f = ethernet(
            &parse_mac("52:54:00:12:34:56").unwrap(),
            &parse_mac("52:54:00:aa:bb:cc").unwrap(),
            0x0800,
            &packet,
        );
        let (worst, outcomes) = run(&args(), &f);
        assert_eq!(worst, Status::Warn, "outcomes: {outcomes:?}");
    }

    #[test]
    fn four_short_bytes_are_reported_as_truncation() {
        // The signature of subtracting a frame checksum the device already stripped: the declared
        // length is right but the payload is four bytes short of it.
        let mut f = frame(b"12345678");
        f.truncate(f.len() - 4);
        let args = Args {
            expect_bytes: 8,
            ..args()
        };
        let (worst, outcomes) = run(&args, &f);
        assert_eq!(worst, Status::Fail, "outcomes: {outcomes:?}");
    }

    #[test]
    fn every_fuzz_frame_is_transmittable() {
        // The malformed frames only test the kernel if they are actually transmittable, so each one
        // has to be a whole ethernet frame.
        let (kernel_ip, peer_ip) = addresses();
        let source = parse_mac("52:54:00:12:34:56").unwrap();
        let destination = parse_mac("52:54:00:aa:bb:cc").unwrap();
        let frames = fuzz_frames(&source, &destination, &peer_ip, &kernel_ip);
        assert!(frames.len() >= 12);
        for (label, f) in &frames {
            assert!(!f.is_empty(), "{label} built an empty frame");
            assert!(f.len() <= 1514, "{label} is too long to transmit");
        }
    }

    #[test]
    fn an_arp_request_from_the_kernel_is_answered() {
        let (kernel_ip, peer_ip) = addresses();
        let kernel_mac = parse_mac("52:54:00:aa:bb:cc").unwrap();
        let my_mac = parse_mac("52:54:00:12:34:56").unwrap();
        let request = arp(1, &kernel_mac, &kernel_ip, &BROADCAST, &peer_ip);

        let mut capture = MockPcap::new();
        let mut test = Test::new(Vec::new());
        handle_arp(
            &mut capture,
            &mut test,
            &request,
            &my_mac,
            &kernel_ip,
            &peer_ip,
        );

        assert_eq!(test.kernel_mac, Some(kernel_mac));
        assert!(test.arp_answered);
        assert_eq!(capture.last_arp_operation(), Some(2));
        // The reply has to name the kernel as its target, and claim the address it asked about.
        let reply = capture.sent.last().unwrap();
        assert_eq!(mac_at(reply, 0), kernel_mac);
        assert_eq!(
            ip_at(reply, 28),
            peer_ip,
            "sender must claim the address asked about"
        );
        assert_eq!(
            mac_at(reply, 32),
            kernel_mac,
            "target hardware must be the asker"
        );
        assert_eq!(
            ip_at(reply, 38),
            kernel_ip,
            "target protocol must be the asker"
        );
    }

    #[test]
    fn an_arp_reply_answers_the_liveness_question() {
        let (kernel_ip, peer_ip) = addresses();
        let kernel_mac = parse_mac("52:54:00:aa:bb:cc").unwrap();
        let my_mac = parse_mac("52:54:00:12:34:56").unwrap();
        let reply = arp(2, &kernel_mac, &kernel_ip, &my_mac, &peer_ip);

        let mut capture = MockPcap::new();
        let mut test = Test::new(Vec::new());
        test.stage = Stage::Liveness {
            label: "alive before bad frames",
            deadline: Instant::now() + Duration::from_secs(4),
            answered: false,
        };
        handle_arp(
            &mut capture,
            &mut test,
            &reply,
            &my_mac,
            &kernel_ip,
            &peer_ip,
        );

        assert!(matches!(test.stage, Stage::Liveness { answered: true, .. }));
        assert_eq!(test.worst(), Status::Pass);
        assert_eq!(test.checks.len(), 1);
        assert_eq!(test.checks[0].name, "alive before bad frames");
    }

    #[test]
    fn a_request_not_asked_of_us_is_ignored() {
        let (kernel_ip, peer_ip) = addresses();
        let kernel_mac = parse_mac("52:54:00:aa:bb:cc").unwrap();
        let my_mac = parse_mac("52:54:00:12:34:56").unwrap();
        // The kernel asking about some third address must not be answered by this tool.
        let other = parse_ip("11.11.11.13").unwrap();
        let request = arp(1, &kernel_mac, &kernel_ip, &BROADCAST, &other);

        let mut capture = MockPcap::new();
        let mut test = Test::new(Vec::new());
        handle_arp(
            &mut capture,
            &mut test,
            &request,
            &my_mac,
            &kernel_ip,
            &peer_ip,
        );

        assert!(capture.sent.is_empty());
        assert!(!test.arp_answered);
    }
}
