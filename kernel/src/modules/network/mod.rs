//! Networking code for the kernel
//!
//! The adapter drivers hand over raw ethernet frames, and everything above them lives here. A
//! frame is assembled outermost header first: [UdpLayer] fills in the udp header, [Ip4Layer]
//! resolves the link address of the destination and fills in the ipv4 header, and
//! [EthernetLayer] fills in the ethernet header and queues the result for transmission.
//!
//! Two rules apply to every frame that leaves this module. The ipv4 header checksum and the udp
//! checksum are computed in software: the drivers are not asked to insert them, so nothing else
//! would. The ethernet frame checksum is *not* computed here, because the drivers set the
//! insert-fcs bit on transmit and would otherwise append a second checksum after this module's
//! bytes, which the receiver reads as part of the payload.
//!
//! The same reasoning applies on the way in. The drivers strip the frame checksum out of received
//! packets, so a received length never includes it.
//!
//! Kernel code that only has to put a datagram on the wire uses [UdpSender] (or the one-shot
//! [send_udp]). Code that receives binds a port: [UdpListener] takes the port and a [UdpPeer]
//! filter saying whose traffic it wants, which may be one address and port, one port from any
//! address, or anything, and several listeners may share a port that way as long as the datagram a
//! peer sends is accepted by only the narrowest of them. [get_udp] and [bind_udp] hand out a
//! [UdpLayer], which is the connected form: a port that accepts anything, plus one destination its
//! traffic goes to. Sending from any of them reports why a datagram could not leave as
//! [UdpSendError], and binding reports why an endpoint could not be taken as [UdpBindError].
//!
//! The datagrams a listener is handed are those that arrived on its port at an address this station
//! answers for, which today means its one ipv4 address, the limited broadcast address, or a
//! multicast group it was told to accept: there is no way to configure another address to bind to.

use core::net::{IpAddr, Ipv4Addr};

use alloc::{
    boxed::Box,
    collections::btree_map::{BTreeMap, Entry},
    string::String,
};
use futures::StreamExt;

use crate::{
    new_stream, AsyncLocked, AsyncLockedArc, IrqStreamReader, IrqStreamWriter, Locked,
    StreamReader, StreamWriter,
};

pub mod intel;
mod loopback;
pub mod tcp;

/// Log a message only when extra kernel logging is enabled.
///
/// Every packet passes through the code using this macro, so the per packet traces have to be
/// optional. Only usable from async functions, and only outside of interrupt context.
macro_rules! net_print {
    ($($arg:tt)*) => {
        if crate::DEBUG_PRINT.load(core::sync::atomic::Ordering::SeqCst) {
            crate::VGA.print_str_async(&alloc::format!($($arg)*)).await;
        }
    };
}

/// Log a message only when extra kernel logging is enabled, from a synchronous context.
///
/// The packet builders are synchronous, so they cannot use [net_print!].
macro_rules! net_print_sync {
    ($($arg:tt)*) => {
        if crate::DEBUG_PRINT.load(core::sync::atomic::Ordering::SeqCst) {
            crate::VGA.print_str(&alloc::format!($($arg)*));
        }
    };
}

/// Report one frame this machine sent or received, when the machine was built to dump frames.
///
/// [net_print!] is switched by `DEBUG_PRINT`, which the kernel turns on for the whole machine, so
/// it prints whether or not anybody is reading. A frame dump is different in kind: it is once per
/// frame, it is hundreds of characters, and on the receive path the time spent writing it is time
/// in which no frame is coming off the adapter. Whether that trade is worth making belongs to the
/// machine rather than to the code, so it is decided while the kernel is built: the check expands
/// to `true` or `false` at compile time, and a machine that does not ask for frame dumps neither
/// pays for the formatting nor carries it.
///
/// Anything worth reading once per frame on every machine - a dropped datagram, a bad checksum, a
/// frame that could not be parsed - stays on [net_print!] instead.
macro_rules! frame_print {
    ($($arg:tt)*) => {
        if doors_macros::config_check_equals!(net_frame_prints, "true")
            && crate::DEBUG_PRINT.load(core::sync::atomic::Ordering::SeqCst)
        {
            crate::VGA.print_str_async(&alloc::format!($($arg)*)).await;
        }
    };
}

/// Synchronous counterpart of [frame_print!], for the packet builders.
macro_rules! frame_print_sync {
    ($($arg:tt)*) => {
        if doors_macros::config_check_equals!(net_frame_prints, "true")
            && crate::DEBUG_PRINT.load(core::sync::atomic::Ordering::SeqCst)
        {
            crate::VGA.print_str(&alloc::format!($($arg)*));
        }
    };
}

/// The ipv4 address of the interface, as the four octets used on the wire.
///
/// There is no address configuration mechanism yet: there is no dhcp client, and the machine
/// configuration has no address field. This is therefore both the source address of outgoing
/// packets and the only address arp requests are answered for.
const MY_IPV4_OCTETS: [u8; 4] = [11, 11, 11, 12];

/// The bytes of ethernet and ipv4 header that precede a udp datagram.
///
/// The frame checksum is not counted, because the drivers insert it in hardware.
const IP_FRAME_HEADER_BYTES: usize = 14 + 20;

/// The largest ethernet frame handed to a driver, not counting the frame checksum.
///
/// This is the standard ethernet maximum rather than the size of the packet buffer, because the
/// transmit rings back a frame with one buffer each and a frame larger than the media maximum
/// cannot be sent at all. Fragmenting at the ipv4 layer is not implemented, so anything that does
/// not fit here is dropped.
const MAX_FRAME_SIZE: usize = 1514;

/// The first source port handed out for outgoing datagrams.
const FIRST_SOURCE_PORT: u16 = 49152;
/// The last source port handed out for outgoing datagrams.
const LAST_SOURCE_PORT: u16 = 65535;

/// The number of datagrams buffered for one bound udp port.
///
/// A datagram that arrives when this is full is dropped rather than queued, because the receive
/// loop cannot stop for one slow listener. The size is therefore a trade between absorbing a
/// burst and the buffer memory every bound port holds.
const UDP_QUEUE_SIZE: usize = 32;

/// Milliseconds between arp requests sent for one destination.
const ARP_REQUEST_RETRY_MS: u64 = 500;
/// Milliseconds a destination is given to answer before the packet that asked is dropped.
///
/// This has to be longer than the interval between switching a receiver on and it actually
/// accepting frames, which is neither obvious nor short. The e1000 model this kernel is tested
/// against refuses all ingress for a second after every write to RCTL: `set_rx_control` arms
/// `flush_queue_timer` at +1000 ms (hw/net/e1000.c), and while that timer is pending
/// `e1000_can_receive` reports false and `e1000_receive_iov` takes nothing. Real hardware is not
/// much kinder, because a link that has to negotiate does not receive until it has finished. A
/// reply to the first request of a boot therefore cannot reach a resolution that gave up in a
/// hundred milliseconds, so the first datagram of every boot was dropped on a network that was
/// answering perfectly well.
const ARP_RESOLVE_TIMEOUT_MS: u64 = 3000;
/// The number of arp requests sent for one destination before a packet is dropped.
///
/// The total budget divided into the interval between requests.
const ARP_REQUEST_TRIES: u32 = (ARP_RESOLVE_TIMEOUT_MS / ARP_REQUEST_RETRY_MS) as u32;
/// Yields waited per millisecond on a machine that offers no counter.
///
/// A stand-in, not a calibration: it keeps the fallback short rather than pretending to measure
/// anything. See [wait_for_ms].
const FALLBACK_YIELDS_PER_MS: u32 = 50;

/// Wait for `done` to become true, or for `ms` milliseconds to pass, whichever comes first.
///
/// Returns whether `done` was ever seen to be true.
///
/// The wait is measured against the free running counter rather than counted in yields: a pass
/// over a run queue whose tasks are all parked takes nanoseconds, so a yield budget is a fraction
/// of its nominal length on a quiet machine, which is precisely when a driver waiting for a peer
/// most needs the wait to be real. [crate::modules::timer::delay_ms_async] is not used either: it
/// reserves a hardware timer channel on every call, and a machine has only a handful.
///
/// Every poll in between is a yield, which is what lets the event waited for be delivered by some
/// other task.
pub(crate) async fn wait_for_ms<F: FnMut() -> bool>(ms: u64, mut done: F) -> bool {
    if ms == 0 {
        return done();
    }
    match crate::modules::timer::micros() {
        Some(start) => {
            let deadline = start + ms * 1000;
            loop {
                if done() {
                    return true;
                }
                crate::executor::AsyncTask::yield_now().await;
                // The condition is tested once more after the deadline as well, because the event
                // may have arrived during the yield that ended the wait and an answer that arrived
                // is never thrown away.
                if crate::modules::timer::micros().map_or(true, |now| now >= deadline) {
                    return done();
                }
            }
        }
        None => {
            for _ in 0..ms as u32 * FALLBACK_YIELDS_PER_MS {
                if done() {
                    return true;
                }
                crate::executor::AsyncTask::yield_now().await;
            }
            done()
        }
    }
}

/// Wait roughly `ms` milliseconds, letting every other task run in the meantime.
///
/// See [wait_for_ms], of which this is the version that waits for nothing but time.
pub(crate) async fn wait_ms(ms: u64) {
    wait_for_ms(ms, || false).await;
}

/// A point `ms` milliseconds in the future, or [None] on a machine that cannot tell the time.
///
/// Paired with [reached], for the waits that must keep polling while they wait and so cannot use
/// [wait_ms].
pub(crate) fn deadline_after_ms(ms: u64) -> Option<u64> {
    crate::modules::timer::micros().map(|now| now + ms * 1000)
}

/// Whether a wait started with [deadline_after_ms] is over.
///
/// The yield count is the fallback for a machine with no counter, where it is all that is left:
/// a bound that is too short makes a driver retry sooner, which is the harmless direction.
pub(crate) fn reached(deadline: Option<u64>, yields: u32) -> bool {
    match deadline {
        Some(limit) => crate::modules::timer::micros().map_or(true, |now| now >= limit),
        None => yields >= FALLBACK_YIELDS_PER_TIMEOUT,
    }
}

/// The fallback bound in yields for a wait that has no counter to run down.
const FALLBACK_YIELDS_PER_TIMEOUT: u32 = 200_000;

lazy_static::lazy_static! {
    /// Represents all network adapters for the kernel
    static ref NETWORK_ADAPTERS: AsyncLocked<BTreeMap<String, RegisteredAdapter>> =
        AsyncLocked::new(BTreeMap::new());
    /// The lookup table to convert ip addresses to mac addresses
    static ref IP_TO_MAC_TABLE: AsyncLockedArc<BTreeMap<core::net::IpAddr, MacAddress>> = AsyncLockedArc::new(BTreeMap::new());
    /// The listeners expecting incoming datagrams, by the port each one bound and the remote end
    /// it accepts traffic from.
    ///
    /// One port can appear several times with different filters, which is what lets a listener for
    /// one particular peer share a port with one that accepts anyone. [lookup_listener] decides
    /// which of them a datagram belongs to.
    static ref UDP_PORTS_INCOMING: AsyncLockedArc<BTreeMap<(u16, UdpPeer), StreamWriter<UdpPacket>>> =
        AsyncLockedArc::new(BTreeMap::new());
    /// The next source port to try in [allocate_source_port].
    static ref NEXT_SOURCE_PORT: Locked<u16> = Locked::new(FIRST_SOURCE_PORT);
}

/// A network adapter that has been registered with the stack.
///
/// The link address is stored alongside the transmit queue because the adapter itself is consumed
/// when it starts running, and outgoing frames need both. Every field of an ethernet header except
/// the source address is filled in from this, and the driver overwrites the source address with
/// whatever the card reports.
#[derive(Clone)]
struct RegisteredAdapter {
    /// The link address of the card.
    mac: MacAddress,
    /// The queue frames are transmitted through.
    sender: IrqStreamWriter<RawEthernetPacket>,
}

/// True once [receive_packets] has been polled and is therefore taking frames off its adapter.
///
/// See [wait_for_receiver] for why anybody would need to know.
static RECEIVE_TASK_LIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Milliseconds [wait_for_receiver] is prepared to wait for the receive task to appear.
///
/// Generous, because the alternative to waiting is publishing an adapter that cannot receive, and
/// because the only cost of the bound being long is a slower boot on a machine whose driver has
/// already failed.
const RECEIVE_STARTUP_WAIT_MS: u64 = 2000;

/// Wait until the task that receives frames for this adapter has started running.
///
/// Publishing an adapter is what makes the whole stack usable: [get_network_adapter] hands out its
/// transmit queue, and anything that sends first has to resolve a link address, which means sending
/// an arp request and then waiting for [receive_packets] to record the answer. That task is spawned
/// here rather than run, and it takes a few passes over the executor's queues before its first
/// poll, so sending was possible well before receiving was. Every address resolved in that window
/// failed: the reply arrived while nobody was reading, and was recorded too late for the request
/// that had already given up its attempts. Waiting for the task to report in costs one pass on a
/// working machine and turns that class of failure into nothing at all.
///
/// The bound exists so that a machine whose receive task never starts comes up with a network that
/// does not work instead of a machine that does not boot.
async fn wait_for_receiver() {
    for _ in 0..RECEIVE_STARTUP_WAIT_MS {
        if RECEIVE_TASK_LIVE.load(core::sync::atomic::Ordering::Acquire) {
            return;
        }
        wait_ms(1).await;
    }
    net_print_sync!("No receive task started for the network adapter, sending anyway\r\n");
}

/// Register a network adapter
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
pub async fn register_network_adapter(mut na: NetworkAdapter) {
    // The link address has to be read before the adapter is moved into the task that runs it,
    // because outgoing frames need it and it is not available afterwards.
    let mac = na.get_mac_address().await;
    //TODO implement an automatic naming scheme
    use alloc::string::ToString;
    let name = "net0".to_string();
    crate::VGA
        .print_str_async(&alloc::format!(
            "Registering a network adapter for {} at {:?}\r\n",
            name,
            mac
        ))
        .await;
    crate::VGA
        .print_str_async("Spawning network code\r\n")
        .await;
    let nas = na.get_sender();
    let r = crate::executor::spawn(async move {
        crate::VGA.print_str_async("Running network code\r\n").await;
        na.run(mac).await;
    });
    crate::VGA
        .print_str_async(&alloc::format!("RESULT Spawning network code: {:?}\r\n", r))
        .await;
    // The adapter is published only once frames can actually be taken off it, which cannot be
    // before the task that takes them has been spawned and polled. Publishing earlier lets a caller
    // send, and a reply to anything it sends would arrive for a loop that does not exist yet.
    wait_for_receiver().await;
    {
        let mut nal = NETWORK_ADAPTERS.lock().await;
        nal.insert(name.clone(), RegisteredAdapter { mac, sender: nas });
    }
}

/// Grab a network adapter by name
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
pub async fn get_network_adapter(s: &str) -> Option<IrqStreamWriter<RawEthernetPacket>> {
    let nal = NETWORK_ADAPTERS.lock().await;
    nal.get(s).map(|a| a.sender.clone())
}

/// Pick a source port that nothing else is listening on.
///
/// Ports are taken from the dynamic range and handed out round robin, so a layer that is dropped
/// and recreated does not immediately collide with its own previous binding. A port is taken if any
/// listener holds it, whatever filter that listener uses, because outgoing datagrams would
/// otherwise come back split between the new sender and the existing listener.
fn allocate_source_port() -> Option<u16> {
    let mut next = NEXT_SOURCE_PORT.sync_lock();
    let ports = UDP_PORTS_INCOMING.sync_lock();
    for _ in FIRST_SOURCE_PORT..=LAST_SOURCE_PORT {
        let port = *next;
        *next = if port == LAST_SOURCE_PORT {
            FIRST_SOURCE_PORT
        } else {
            port + 1
        };
        if !ports.keys().any(|(bound, _)| *bound == port) {
            return Some(port);
        }
    }
    None
}

/// The remote end that a listener accepts incoming datagrams from.
///
/// Every listener only ever sees the datagrams that arrive on the port it bound, on the address
/// this station answers for; this selects among those by where they came from. A listener that
/// wants one particular peer therefore has to say so, because a port on its own accepts anyone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UdpPeer {
    /// Datagrams from any address and any port.
    Any,
    /// Datagrams sent from this port, whatever address they came from.
    Port(u16),
    /// Datagrams sent from this address and this port.
    Endpoint(IpAddr, u16),
}

impl UdpPeer {
    /// True when a datagram that arrived from `address`:`source_port` is one this filter accepts.
    fn matches(&self, address: IpAddr, source_port: u16) -> bool {
        match self {
            UdpPeer::Any => true,
            UdpPeer::Port(port) => *port == source_port,
            UdpPeer::Endpoint(peer_address, peer_port) => {
                *peer_address == address && *peer_port == source_port
            }
        }
    }

    /// How narrow the filter is, least narrow first.
    ///
    /// This is the order the variants are declared in, and [matching_peer] uses it to serve a
    /// datagram to the narrowest listener that accepts it.
    fn specificity(&self) -> u8 {
        match self {
            UdpPeer::Any => 0,
            UdpPeer::Port(_) => 1,
            UdpPeer::Endpoint(_, _) => 2,
        }
    }
}

impl core::fmt::Display for UdpPeer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            UdpPeer::Any => f.write_str("any sender"),
            UdpPeer::Port(port) => write!(f, "any sender from port {port}"),
            UdpPeer::Endpoint(address, port) => write!(f, "sender {address}:{port}"),
        }
    }
}

/// Take a binding, registering `writer` to receive the datagrams that arrive on `port` from a
/// remote end matching `peer`.
///
/// Returns [false] when that exact binding is already held. Two listeners on one binding would each
/// silently get part of the traffic with no way of finding out the other existed, which is worse
/// than refusing the second.
fn bind_port(port: u16, peer: UdpPeer, writer: StreamWriter<UdpPacket>) -> bool {
    match UDP_PORTS_INCOMING.sync_lock().entry((port, peer)) {
        Entry::Vacant(slot) => {
            slot.insert(writer);
            true
        }
        Entry::Occupied(_) => false,
    }
}

/// Release a binding taken by [bind_port], which is what allows the port to be bound again.
fn unbind_port(port: u16, peer: UdpPeer) {
    UDP_PORTS_INCOMING.sync_lock().remove(&(port, peer));
}

/// The listener that a datagram arriving on `port` from `address`:`source_port` belongs to.
///
/// The writer is copied out of the table rather than used through it. [AsyncLocked::sync_lock]
/// spins rather than yielding, so holding it across the write would wedge every other user of the
/// table if the write suspended on a full queue.
fn lookup_listener(
    port: u16,
    address: IpAddr,
    source_port: u16,
) -> Option<StreamWriter<UdpPacket>> {
    let listeners = UDP_PORTS_INCOMING.sync_lock();
    matching_peer(
        listeners
            .iter()
            .filter_map(|((listener_port, peer), _)| (*listener_port == port).then_some(peer)),
        address,
        source_port,
    )
    .and_then(|peer| listeners.get(&(port, *peer)).cloned())
}

/// The narrowest filter among the ones bound to a port that accepts a datagram from
/// `address`:`source_port`, or [None] when none of them does.
///
/// Split out of [lookup_listener], which needs the table of live listeners, so that the rule about
/// which of two listeners sharing a port is served can be tested on its own.
fn matching_peer<'a>(
    bound: impl Iterator<Item = &'a UdpPeer>,
    address: IpAddr,
    source_port: u16,
) -> Option<&'a UdpPeer> {
    bound
        .filter(|peer| peer.matches(address, source_port))
        .max_by_key(|peer| peer.specificity())
}

/// Test which listener a datagram is served by when a port carries several filters.
#[doors_macros::doors_test]
fn udp_peer_matching_test() -> Result<(), ()> {
    let peer: IpAddr = [11, 11, 11, 11].into();
    let other: IpAddr = [11, 11, 11, 13].into();
    let any = UdpPeer::Any;
    let by_port = UdpPeer::Port(69);
    let endpoint = UdpPeer::Endpoint(peer, 69);

    // What each filter accepts, and what it refuses.
    assert!(matching_peer([any].iter(), other, 1024) == Some(&any));
    assert!(matching_peer([by_port].iter(), other, 1024).is_none());
    assert!(matching_peer([by_port].iter(), other, 69) == Some(&by_port));
    assert!(matching_peer([endpoint].iter(), other, 69).is_none());
    assert!(matching_peer([endpoint].iter(), peer, 1024).is_none());
    assert!(matching_peer([endpoint].iter(), peer, 69) == Some(&endpoint));

    // The narrowest listener sharing the port is the one served, and a datagram it refuses still
    // reaches the listener that accepts anything.
    let all = [any, by_port, endpoint];
    assert!(matching_peer(all.iter(), peer, 69) == Some(&endpoint));
    assert!(matching_peer(all.iter(), peer, 1024) == Some(&any));
    assert!(matching_peer(all.iter(), other, 69) == Some(&by_port));

    // Nothing bound, or something bound that accepts neither this peer nor this port.
    assert!(matching_peer(core::iter::empty(), peer, 69).is_none());
    assert!(matching_peer([by_port].iter(), peer, 70).is_none());
    Ok(())
}

/// The link layer every station uses until there is a way to choose between adapters, or [None]
/// while no adapter has been registered.
///
/// The destination address is a placeholder, because it is resolved per packet in [Ip4Layer]; only
/// the source address and the transmit queue matter here. Every caller treats a missing adapter as
/// worth retrying, so the reason is left for them to name.
async fn default_ethernet() -> Option<EthernetLayer> {
    let adapter = {
        let nal = NETWORK_ADAPTERS.lock().await;
        nal.first_key_value().map(|(_, a)| a.clone())
    }?;
    Some(EthernetLayer::new(
        MacAddress::broadcast(),
        adapter.mac,
        adapter.sender,
    ))
}

/// Get an object for sending and receiving udp traffic
///
/// Returns [None] when no adapter is registered yet, or when every source port is bound. The
/// caller is expected to retry, so this is not an error in either case. Use [bind_udp] to find out
/// which of them happened.
pub async fn get_udp(ip: core::net::IpAddr, dest: u16) -> Option<UdpLayer> {
    bind_udp(ip, dest).await.ok()
}

/// The reason a udp datagram could not be built or handed to an adapter.
///
/// Every variant describes a datagram that left the kernel in no state at all, so a caller that
/// cares about delivery has to retry or report the loss; nothing here means a peer failed to
/// acknowledge anything, because udp has no acknowledgements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UdpSendError {
    /// No network adapter has been registered yet.
    ///
    /// Driver probing happens in parallel with the rest of the kernel, so this is normally worth
    /// retrying rather than treating as a failure.
    NoAdapter,
    /// Every port in the dynamic range is already taken by another sender or listener.
    NoSourcePort,
    /// The payload cannot be carried by one ethernet frame.
    ///
    /// The length is the size that was rejected. Fragmenting at the ipv4 layer is not implemented,
    /// so the only remedy is a smaller payload.
    PayloadTooLong(usize),
    /// The destination is not an ipv4 address, and only ipv4 can be sent.
    NotIpv4,
    /// The link address of the destination could not be resolved, so the frame has nowhere to go.
    ///
    /// The address that could not be resolved is carried. Either nothing answered the arp requests
    /// or the destination is on a network the adapter is not attached to.
    NoLinkAddress(IpAddr),
}

impl core::fmt::Display for UdpSendError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            UdpSendError::NoAdapter => f.write_str("no network adapter is registered"),
            UdpSendError::NoSourcePort => f.write_str("no free udp source port"),
            UdpSendError::PayloadTooLong(len) => {
                write!(f, "a {len} byte payload does not fit in one frame")
            }
            UdpSendError::NotIpv4 => f.write_str("only ipv4 destinations can be sent to"),
            UdpSendError::NoLinkAddress(ip) => write!(f, "no link address resolved for {ip}"),
        }
    }
}

/// Get an object for sending and receiving udp traffic, reporting why there is none.
///
/// The layer returned holds a source port bound for its whole lifetime, which is what allows the
/// receive task to deliver datagrams to it; the port is released when the layer is dropped.
///
/// # Errors
///
/// [UdpSendError::NoAdapter] when no adapter is registered yet, and [UdpSendError::NoSourcePort]
/// when every source port is bound.
pub async fn bind_udp(ip: core::net::IpAddr, dest: u16) -> Result<UdpLayer, UdpSendError> {
    let ethernet = default_ethernet().await.ok_or(UdpSendError::NoAdapter)?;
    let source = allocate_source_port().ok_or(UdpSendError::NoSourcePort)?;
    let ip = Ip4Layer::new(ethernet, ip, IpAddr::from(MY_IPV4_OCTETS));
    UdpLayer::new(ip, source, dest).ok_or(UdpSendError::NoSourcePort)
}

/// Why a udp port could not be bound for reception.
///
/// The two conditions are the ones a caller can act on: waiting for a driver in the first case, and
/// choosing another port or a narrower [UdpPeer] in the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpBindError {
    /// No network adapter has been registered yet.
    ///
    /// Driver probing happens in parallel with the rest of the kernel, so this is normally worth
    /// retrying rather than treating as a failure.
    NoAdapter,
    /// A listener already holds this port with this exact peer filter.
    ///
    /// The port that could not be taken is carried. Another listener using a different filter on
    /// the same port is not in the way, and both keep receiving what they asked for.
    PortInUse(u16),
}

impl core::fmt::Display for UdpBindError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            UdpBindError::NoAdapter => f.write_str("no network adapter is registered"),
            UdpBindError::PortInUse(port) => {
                write!(
                    f,
                    "port {port} is already bound by a listener with the same peer filter"
                )
            }
        }
    }
}

/// A send only udp endpoint, for kernel code that has to put datagrams on the wire.
///
/// Unlike the [UdpLayer] handed out by [bind_udp], a sender is not registered with the receive
/// task, so it consumes no bound port and no receive queue, and it can send to a different
/// destination with every call. That is the whole trade: a reply has no listener to arrive at, so
/// anything that expects an answer wants a [UdpLayer] instead.
///
/// [UdpSender::new] fails only when there is no adapter or no free port, both of which can fix
/// themselves as boot continues, so callers are expected to retry.
pub struct UdpSender {
    /// The link layer datagrams are transmitted over, which also holds the transmit queue.
    ethernet: EthernetLayer,
    /// The ipv4 address placed in the source field of every datagram.
    src: IpAddr,
    /// The port placed in the source field of every datagram.
    ///
    /// A sender always uses the same one, so a peer that replies anyway reaches a station that can
    /// be identified even though nothing here is listening.
    source: u16,
}

impl UdpSender {
    /// Build a sender for the first registered adapter with an ephemeral source port.
    ///
    /// # Errors
    ///
    /// [UdpSendError::NoAdapter] when no adapter is registered yet, and [UdpSendError::NoSourcePort]
    /// when every source port is bound.
    pub async fn new() -> Result<Self, UdpSendError> {
        Ok(Self {
            ethernet: default_ethernet().await.ok_or(UdpSendError::NoAdapter)?,
            src: IpAddr::from(MY_IPV4_OCTETS),
            source: allocate_source_port().ok_or(UdpSendError::NoSourcePort)?,
        })
    }

    /// The port datagrams are sent from.
    pub fn source_port(&self) -> u16 {
        self.source
    }

    /// Send `data` to `dest`:`dest_port` as one datagram.
    ///
    /// The datagram is handed to the adapter's transmit queue; a queue that has to wait for room
    /// suspends this task, so the queue can only be lost to the conditions reported as errors.
    ///
    /// # Errors
    ///
    /// [UdpSendError::PayloadTooLong] if the datagram does not fit in one frame,
    /// [UdpSendError::NotIpv4] if `dest` is not an ipv4 address, and
    /// [UdpSendError::NoLinkAddress] if the arp requests for `dest` go unanswered.
    pub async fn send_to(
        &self,
        dest: IpAddr,
        dest_port: u16,
        data: &[u8],
    ) -> Result<(), UdpSendError> {
        let ipv4 = Ip4Layer::new(self.ethernet.clone(), dest, self.src);
        send_payload(&ipv4, self.source, dest_port, data).await
    }
}

/// Send one datagram to `dest`:`dest_port` without keeping any endpoint around.
///
/// This is the shortest way for kernel code to produce udp traffic. Each call picks a fresh
/// ephemeral source port, and nothing is listening on it once the call returns, so replies are
/// dropped by the receive task; use [bind_udp] or [UdpSender] when a destination is used more than
/// once, which avoids picking a new port per datagram.
///
/// # Errors
///
/// The errors of [UdpSender::new] and of [UdpSender::send_to].
pub async fn send_udp(dest: IpAddr, dest_port: u16, data: &[u8]) -> Result<(), UdpSendError> {
    let sender = UdpSender::new().await?;
    sender.send_to(dest, dest_port, data).await
}

/// A mac address for an ethernet network adapter
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MacAddress {
    /// The bytes of the mac address
    address: [u8; 6],
}

impl MacAddress {
    /// Get the broadcast mac address
    pub fn broadcast() -> Self {
        Self { address: [0xff; 6] }
    }

    /// True when this is a group address rather than a single station address.
    ///
    /// The least significant bit of the first octet is the group bit on ethernet.
    fn is_group(&self) -> bool {
        self.address[0] & 1 == 1
    }
}

impl From<&[u8]> for MacAddress {
    fn from(a: &[u8]) -> Self {
        Self {
            address: [a[0], a[1], a[2], a[3], a[4], a[5]],
        }
    }
}

impl From<u64> for MacAddress {
    fn from(value: u64) -> Self {
        let a = value.to_le_bytes();
        Self {
            address: [a[0], a[1], a[2], a[3], a[4], a[5]],
        }
    }
}

impl From<MacAddress> for u64 {
    fn from(value: MacAddress) -> u64 {
        let a: [u8; 8] = [
            value.address[0],
            value.address[1],
            value.address[2],
            value.address[3],
            value.address[4],
            value.address[5],
            0,
            0,
        ];
        u64::from_le_bytes(a)
    }
}

/// Test the mac address conversion to and from u64
#[doors_macros::doors_test]
fn mac_address_conversion_test() -> Result<(), ()> {
    let mac = MacAddress {
        address: [1, 2, 3, 4, 5, 6],
    };
    let b: u64 = mac.into();
    assert_eq!(b, 0x060504030201);
    let mac2: MacAddress = b.into();
    assert_eq!(mac.address, mac2.address);
    Ok(())
}

/// The trait that defines common functionality for network adapters
#[enum_dispatch::enum_dispatch]
pub trait NetworkAdapterTrait {
    /// Retrieve the mac address for the network adapter
    async fn get_mac_address(&mut self) -> MacAddress;
    /// Get the receiver
    fn get_receiver(&self) -> Option<IrqStreamReader<RawEthernetPacket>>;
    /// Get a new packet sender queue clone
    fn get_sender(&self) -> IrqStreamWriter<RawEthernetPacket>;
    /// Sends pending packets
    async fn send_pending_packets(self);
}

/// A network adapter
#[doors_macros::enum_module_filter]
#[enum_dispatch::enum_dispatch(NetworkAdapterTrait)]
pub enum NetworkAdapter {
    /// The intel pro 1000 device
    #[doors_module = "intelpro1000"]
    IntelPro1000(intel::pro1000::IntelPro1000Device),
    /// a loopback device
    Loopback(loopback::NetworkLoopback),
}

/// Process network packets received
pub async fn receive_packets(
    mymac: MacAddress,
    mut r: IrqStreamReader<RawEthernetPacket>,
    s: IrqStreamWriter<RawEthernetPacket>,
) {
    RECEIVE_TASK_LIVE.store(true, core::sync::atomic::Ordering::Release);
    loop {
        while let Some(packet) = r.next().await {
            if let Ok(ep) = (&packet).try_into() {
                let ep: RawEthernetFrame = ep;
                frame_print!("Received packet: {:02x?}\r\n", ep);
                if let Ok(df) = (&ep).try_into() {
                    let df: EthernetFrame = df;
                    // The receiver is programmed to pass broadcast and all multicast, so frames
                    // for another station's unicast address are still filtered here.
                    if df.header.destination != mymac && !df.header.destination.is_group() {
                        frame_print!("Received frame for another link address\r\n");
                        continue;
                    }
                    match df.contents {
                        PacketReference::Ipv4(ipv4_packet) => {
                            if !is_for_us(ipv4_packet.header.destination) {
                                frame_print!("Received ip packet for another address\r\n");
                                continue;
                            }
                            match ipv4_packet.data {
                                IpPacketData::Tcp(t) => {
                                    if !tcp_checksum_valid(&ipv4_packet.header, &t) {
                                        net_print!("Received tcp segment with a bad checksum\r\n");
                                        continue;
                                    }
                                    // The four tuple that identifies which connection or listener a
                                    // segment belongs to is built from the sender's address in the
                                    // ipv4 header and the ports in the segment, so both are handed
                                    // to the tcp layer together.
                                    let source =
                                        IpAddr::V4(Ipv4Addr::from(ipv4_packet.header.source));
                                    tcp::dispatch(source, &t);
                                }
                                IpPacketData::Udp(d) => {
                                    if !udp_checksum_valid(&ipv4_packet.header, &d) {
                                        net_print!("Received udp packet with a bad checksum\r\n");
                                        continue;
                                    }
                                    // The sender's address comes from the ipv4 header, and picks
                                    // which of the listeners that share the destination port, if
                                    // any, the datagram belongs to. It is recorded on the packet as
                                    // well, so that a listener can tell its peers apart and reply.
                                    let source =
                                        IpAddr::V4(Ipv4Addr::from(ipv4_packet.header.source));
                                    let destination = d.header.destination;
                                    match lookup_listener(
                                        destination,
                                        source,
                                        d.header.source,
                                    ) {
                                        // The datagram is handed over without waiting. Every
                                        // port and every arp request share this one task, so
                                        // pausing for a listener that has stopped reading would
                                        // stop reception for all of them; a full queue sheds
                                        // datagrams instead, which is what udp is allowed to do.
                                        Some(listener) => {
                                            if listener.try_write(d.to_owned(source)).is_err() {
                                                net_print!(
                                                    "Dropping udp datagram for port {}, its queue is full\r\n",
                                                    destination
                                                );
                                            }
                                        }
                                        None => net_print!(
                                            "Received udp packet for port {} from {} with no matching listener\r\n",
                                            destination,
                                            source
                                        ),
                                    }
                                }
                                _ => {
                                    frame_print!(
                                        "Received unhandled ip packet: {:02x?}\r\n",
                                        ipv4_packet.header
                                    );
                                }
                            }
                        }
                        PacketReference::Arp(arp) => {
                            frame_print!("Received arp packet: {:02x?}\r\n", arp);
                            if arp.operation == 2 {
                                if let Some(ip) = arp.get_sender_protocol_address() {
                                    if let Some(mac) = arp.get_sender_mac_address() {
                                        frame_print!("Recorded {} at {:?}\r\n", ip, mac);
                                        IP_TO_MAC_TABLE.sync_lock().insert(ip, mac);
                                    }
                                }
                            } else if arp.operation == 1
                                && arp.address_length == 6
                                && arp.protocol_length == 4
                                && arp.target_protocol_address == &MY_IPV4_OCTETS[..]
                            {
                                // The address lengths are checked because the reply copies them
                                // around, and a request claiming a hardware address of an absurd
                                // size must not be able to write past the frame buffer.
                                let my_ip = MY_IPV4_OCTETS;
                                let reply = AddressResolutionProtocolPacket {
                                    htype: arp.htype,
                                    ptype: arp.ptype,
                                    address_length: 6,
                                    protocol_length: 4,
                                    operation: 2,
                                    sender_hardware_address: &mymac.address,
                                    sender_protocol_address: &my_ip,
                                    target_hardware_address: arp.sender_hardware_address,
                                    target_protocol_address: arp.sender_protocol_address,
                                };
                                // Unlike a request, which is broadcast, a reply goes to the station
                                // that asked for it.
                                let layer = EthernetLayer::new(df.header.source, mymac, s.clone());
                                let mut rp = RawEthernetPacket::new_box();
                                // The reply is queued without waiting for room on the transmit
                                // side. A transmitter that is backed up must not be able to stall
                                // the reception of everything else, and a station that gets no
                                // answer retransmits its request.
                                if !reply.try_send_raw_packet(&layer, &mut rp) {
                                    net_print!(
                                        "Dropped an arp reply, the transmit queue is full\r\n"
                                    );
                                }
                            }
                        }
                        PacketReference::Unknown(_) => {
                            frame_print!("Received unknown packet: {:02x?}\r\n", df);
                        }
                    }
                } else {
                    // The outer frame parsed, so this is a frame whose contents did not: an ipv4
                    // header that is malformed or claims to be a fragment, or a datagram whose
                    // length field disagrees with the frame. Without a word here, a peer whose
                    // traffic is being refused has nothing to look at but silence.
                    net_print!("Received a frame whose contents could not be parsed\r\n");
                }
                frame_print!("Done processing packet\r\n");
            } else {
                net_print!("Received invalid ethernet frame\r\n");
            }
        }
        crate::executor::AsyncTask::yield_now().await;
    }
}

/// True when an ipv4 destination address in host order is one this interface listens on.
fn is_for_us(destination: u32) -> bool {
    u32::from_be_bytes(MY_IPV4_OCTETS) == destination
        // Limited broadcast.
        || destination == u32::MAX
        // 224.0.0.0/4, which the receiver is configured to accept.
        || destination >> 28 == 0xe
}

impl NetworkAdapter {
    /// Process network packets received
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn run(self, mymac: MacAddress) {
        crate::VGA
            .print_str_async("Starting packet stuff for network interface\r\n")
            .await;
        let r = self.get_receiver();
        if let Some(r) = r {
            let s = self.get_sender();
            crate::executor::spawn(receive_packets(mymac, r, s)).unwrap();
        }
        crate::executor::spawn(self.send_pending_packets()).unwrap();
        crate::VGA
            .print_str_async("Started packet stuff for network interface\r\n")
            .await;
    }
}

/// The maximim amount of data to receive in a single packet
const MAX_RX_PACKET_SIZE: usize = 8192;

/// An ethernet packet header
#[derive(Clone, Debug)]
#[allow(unused)]
pub struct EthernetFrameHeader {
    /// The destination for the packet
    destination: MacAddress,
    /// The source of the packet
    source: MacAddress,
    /// The optional 802.1q vlan data
    vlan: Option<u32>,
    /// The type of the packet
    ethertype: u16,
}

impl EthernetFrameHeader {
    /// Put the contents of the header into a packet
    pub fn add_to_packet(&self, p: &mut RawEthernetPacket) {
        assert!(p.length == 0);
        (&mut p.data[0..6]).copy_from_slice(&self.destination.address);
        (&mut p.data[6..12]).copy_from_slice(&self.source.address);
        let mut offset = 12;
        if let Some(q) = self.vlan {
            (&mut p.data[offset..offset + 4]).copy_from_slice(&q.to_be_bytes());
            offset += 4;
        }
        (&mut p.data[offset..offset + 2]).copy_from_slice(&self.ethertype.to_be_bytes());
        offset += 2;
        p.length = offset;
    }
}

/// Add the 16 bit big endian words of `data` to a one's complement checksum accumulator.
///
/// A trailing odd byte is padded with a zero byte, as required by RFC 1071.
fn checksum_add(data: &[u8], sum: &mut u32) {
    let mut words = data.chunks_exact(2);
    for word in words.by_ref() {
        *sum += u16::from_be_bytes([word[0], word[1]]) as u32;
    }
    if let Some(last) = words.remainder().first() {
        *sum += (*last as u32) << 8;
    }
}

/// Fold an accumulator built by [checksum_add] into a one's complement checksum.
fn checksum_finish(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The checksum of an ipv4 header, including its own checksum field.
///
/// A header whose checksum is correct sums to zero, which is what makes this usable both to
/// compute a checksum (with the field left zero) and to verify one.
fn ipv4_header_checksum(header: &[u8]) -> u16 {
    let mut sum = 0;
    checksum_add(header, &mut sum);
    checksum_finish(sum)
}

/// Compute the udp checksum of the datagram that is already inside `rp`.
///
/// `udp_start` is the offset of the udp header, and `src` and `dst` are the addresses of the ipv4
/// header carrying it. The checksum field of the datagram must be zero when this is called, so the
/// caller writes the header first and patches the result in afterwards.
///
/// A computed checksum of zero means "no checksum" on ipv4, so it is sent as `0xffff` instead.
fn udp_checksum(rp: &RawEthernetPacket, udp_start: usize, src: IpAddr, dst: IpAddr) -> u16 {
    let datagram = match rp.data.get(udp_start..rp.length) {
        Some(d) => d,
        None => return 0,
    };
    // The pseudo header makes a datagram delivered to the wrong address fail its checksum, so the
    // addresses come from the ip header rather than from the datagram itself.
    let (src, dst) = match (v4_octets(src), v4_octets(dst)) {
        (Some(src), Some(dst)) => (src, dst),
        // There is no ipv6 header builder, so nothing that reaches here can be carrying a datagram
        // over ipv6. Leaving the checksum unset is the only option, and ipv6 would require it.
        _ => return 0,
    };
    let mut sum = 0;
    udp_pseudo_header_add(src, dst, datagram.len(), &mut sum);
    checksum_add(datagram, &mut sum);
    let checksum = checksum_finish(sum);
    if checksum == 0 {
        0xffff
    } else {
        checksum
    }
}

/// Add the pseudo header that a udp checksum covers to an accumulator.
///
/// This is the source address, the destination address, a zero byte, the udp protocol number, and
/// the length of the udp header and payload together.
fn udp_pseudo_header_add(src: [u8; 4], dst: [u8; 4], length: usize, sum: &mut u32) {
    checksum_add(&src, sum);
    checksum_add(&dst, sum);
    checksum_add(&[0, 17], sum);
    checksum_add(&(length as u16).to_be_bytes(), sum);
}

/// Compute the tcp checksum of the segment that is already inside `rp`.
///
/// `tcp_start` is the offset of the tcp header, and `src` and `dst` are the addresses of the ipv4
/// header carrying it. The checksum field of the segment must be zero when this is called, so the
/// caller writes the header first and patches the result in afterwards.
///
/// Unlike udp, the tcp checksum is mandatory on ipv4, so it is always sent as computed.
fn tcp_checksum(rp: &RawEthernetPacket, tcp_start: usize, src: IpAddr, dst: IpAddr) -> u16 {
    let segment = match rp.data.get(tcp_start..rp.length) {
        Some(d) => d,
        None => return 0,
    };
    // The pseudo header makes a segment delivered to the wrong address fail its checksum, so the
    // addresses come from the ip header rather than from the segment itself.
    let (src, dst) = match (v4_octets(src), v4_octets(dst)) {
        (Some(src), Some(dst)) => (src, dst),
        // There is no ipv6 header builder, so nothing that reaches here can be carrying a segment
        // over ipv6.
        _ => return 0,
    };
    let mut sum = 0;
    pseudo_header_add(src, dst, 6, segment.len(), &mut sum);
    checksum_add(segment, &mut sum);
    checksum_finish(sum)
}

/// True when a received segment's checksum covers it and its pseudo header.
///
/// A tcp checksum is not optional on ipv4, so a segment whose header sums incorrectly is refused.
/// The verification uses the raw header bytes the segment was parsed out of rather than a
/// reconstruction, so an option block of any length is covered exactly as it arrived.
fn tcp_checksum_valid(ip: &Ipv4PacketHeader, seg: &TcpPacket) -> bool {
    let mut sum = 0;
    pseudo_header_add(
        ip.source.to_be_bytes(),
        ip.destination.to_be_bytes(),
        6,
        seg.head.len() + seg.data.len(),
        &mut sum,
    );
    checksum_add(seg.head, &mut sum);
    checksum_add(seg.data, &mut sum);
    checksum_finish(sum) == 0
}

/// Add the pseudo header that a tcp or udp checksum covers to an accumulator.
///
/// This is the source address, the destination address, a zero byte, the transport protocol
/// number, and the length of the transport header and payload together.
fn pseudo_header_add(src: [u8; 4], dst: [u8; 4], protocol: u8, length: usize, sum: &mut u32) {
    checksum_add(&src, sum);
    checksum_add(&dst, sum);
    checksum_add(&[0, protocol], sum);
    checksum_add(&(length as u16).to_be_bytes(), sum);
}

/// True when a received datagram's checksum covers it and its pseudo header.
///
/// A checksum field of zero means the sender did not compute one, which is permitted on ipv4.
fn udp_checksum_valid(ip: &Ipv4PacketHeader, d: &UdpPacketReference) -> bool {
    if d.header.checksum == 0 {
        return true;
    }
    let mut sum = 0;
    udp_pseudo_header_add(
        ip.source.to_be_bytes(),
        ip.destination.to_be_bytes(),
        d.header.length as usize,
        &mut sum,
    );
    checksum_add(&d.header.to_bytes(), &mut sum);
    checksum_add(d.data, &mut sum);
    // A datagram whose checksum is correct sums to zero.
    checksum_finish(sum) == 0
}

/// The four byte form of an ipv4 address, or [None] if it is not one.
///
/// There is no ipv6 header builder in this module, and an ipv6 address has no first four octets
/// that mean anything as an ipv4 address, so the failure is reported instead of inventing one.
fn v4_octets(value: IpAddr) -> Option<[u8; 4]> {
    match value {
        IpAddr::V4(v4) => Some(v4.octets()),
        IpAddr::V6(_) => None,
    }
}

/// A udp packet header
#[derive(Debug, Default)]
pub struct UdpPacketHeader {
    /// the source port
    source: u16,
    /// the destination port
    destination: u16,
    /// The length of the packet, including the 8 byte header
    length: u16,
    /// The packet checksum
    checksum: u16,
}

/// A udp packet
#[derive(Debug)]
pub struct UdpPacket {
    /// The header of the packet
    header: UdpPacketHeader,
    /// The address the datagram was sent from.
    ///
    /// Not part of the udp header, which carries only ports, so the receive path records it from
    /// the ipv4 header the datagram arrived in. Without it a listener could neither tell its peers
    /// apart nor reply to the one that sent a datagram.
    source: IpAddr,
    /// The actual packet data
    data: Box<[u8]>,
}

impl UdpPacket {
    /// The port the datagram was sent from.
    pub fn source_port(&self) -> u16 {
        self.header.source
    }

    /// The port the datagram arrived on.
    pub fn destination_port(&self) -> u16 {
        self.header.destination
    }

    /// The address the datagram was sent from.
    pub fn source_address(&self) -> IpAddr {
        self.source
    }

    /// The payload of the datagram.
    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

/// A udp packet
#[derive(Debug)]
pub struct UdpPacketReference<'a> {
    /// The header of the packet
    header: UdpPacketHeader,
    /// The actual packet data
    data: &'a [u8],
}

impl UdpPacketHeader {
    /// The eight header bytes in the order they appear on the wire.
    fn to_bytes(&self) -> [u8; 8] {
        let mut b = [0; 8];
        b[0..2].copy_from_slice(&self.source.to_be_bytes());
        b[2..4].copy_from_slice(&self.destination.to_be_bytes());
        b[4..6].copy_from_slice(&self.length.to_be_bytes());
        b[6..8].copy_from_slice(&self.checksum.to_be_bytes());
        b
    }

    /// Add the header to the given packet
    pub fn make_raw_packet(&self, rp: &mut RawEthernetPacket) {
        net_print_sync!("ADDING UDP HEADER: {:?}\r\n", self);
        let _ = rp.push_data(&self.source.to_be_bytes());
        let _ = rp.push_data(&self.destination.to_be_bytes());
        let _ = rp.push_data(&self.length.to_be_bytes());
        let _ = rp.push_data(&self.checksum.to_be_bytes());
    }
}

impl<'a> UdpPacketReference<'a> {
    /// Add the header and payload to the given packet
    pub fn make_raw_packet(&self, rp: &mut RawEthernetPacket) {
        self.header.make_raw_packet(rp);
        let _ = rp.push_data(self.data);
    }

    /// Convert to an owned packet, recording `source` as the address it was sent from.
    ///
    /// The address comes from the ipv4 header rather than from the bytes the reference was parsed
    /// out of, so the code that read the frame has to hand it over.
    pub fn to_owned(self, source: IpAddr) -> UdpPacket {
        UdpPacket {
            header: self.header,
            source,
            data: Box::from(self.data),
        }
    }
}

/// Read a big endian `u16` at an offset.
///
/// Packets arrive from outside the kernel, so every field is read through this rather than by
/// indexing, which would panic on a truncated packet instead of reporting it.
fn be16(value: &[u8], at: usize) -> Result<u16, ()> {
    Ok(u16::from_be_bytes([
        *value.get(at).ok_or(())?,
        *value.get(at + 1).ok_or(())?,
    ]))
}

impl TryFrom<&[u8]> for UdpPacketHeader {
    type Error = ();
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self {
            source: be16(value, 0)?,
            destination: be16(value, 2)?,
            length: be16(value, 4)?,
            checksum: be16(value, 6)?,
        })
    }
}

impl<'a> TryFrom<&'a [u8]> for UdpPacketReference<'a> {
    type Error = ();
    fn try_from(value: &'a [u8]) -> Result<Self, Self::Error> {
        let header = UdpPacketHeader::try_from(value)?;
        // The length field covers the udp header and the payload together. A datagram that claims
        // to be shorter than its own header, or longer than what actually arrived, is not usable,
        // and trusting either bound would hand back a payload of the wrong size.
        let length = header.length as usize;
        if length < 8 || length > value.len() {
            return Err(());
        }
        Ok(Self {
            header,
            data: value.get(8..length).ok_or(())?,
        })
    }
}

/// A tcp packet
#[derive(Debug)]
#[allow(dead_code)]
pub struct TcpPacket<'a> {
    /// The source port
    source: u16,
    /// The destination port
    destination: u16,
    /// Sequence number
    sequence: u32,
    /// acknowledgement number
    ack: u32,
    /// data offset
    data_offset: u8,
    /// various flags
    flags: u8,
    /// Receive window size
    window: u16,
    /// checksum
    checksum: u16,
    /// urgent pointer
    urgent: u16,
    /// The packet options
    options: [u32; 10],
    /// The raw bytes of the tcp header, including the fixed part and any options.
    ///
    /// Not reconstructed from the parsed fields: the receive path verifies the segment checksum
    /// against exactly these bytes, and an option block whose length is unusual has to be covered
    /// byte for byte rather than approximated.
    head: &'a [u8],
    /// Packet data
    data: &'a [u8],
}

impl<'a> TryFrom<&'a [u8]> for TcpPacket<'a> {
    type Error = ();
    fn try_from(value: &'a [u8]) -> Result<Self, Self::Error> {
        let data_offset = *value.get(12).ok_or(())? >> 4;
        // Five words is the fixed header, and the field is four bits wide. A segment claiming a
        // header shorter than that cannot be sliced without running backwards, so it is refused.
        if !(5..=15).contains(&data_offset) {
            return Err(());
        }
        let head_len = data_offset as usize * 4;
        let head = value.get(..head_len).ok_or(())?;
        let mut options: [u32; 10] = [0; 10];
        if data_offset > 5 {
            for (i, c) in value
                .get(20..)
                .ok_or(())?
                .chunks_exact(4)
                .enumerate()
                .take(data_offset as usize - 5)
            {
                let u: u32 = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
                options[i] = u;
            }
        }
        Ok(Self {
            source: u16::from_be_bytes(value.get(0..=1).ok_or(())?.try_into().map_err(|_| ())?),
            destination: u16::from_be_bytes(
                value.get(2..=3).ok_or(())?.try_into().map_err(|_| ())?,
            ),
            sequence: u32::from_be_bytes(value.get(4..=7).ok_or(())?.try_into().map_err(|_| ())?),
            ack: u32::from_be_bytes(value.get(8..=11).ok_or(())?.try_into().map_err(|_| ())?),
            data_offset,
            flags: *value.get(13).ok_or(())?,
            window: u16::from_be_bytes(value.get(14..=15).ok_or(())?.try_into().map_err(|_| ())?),
            checksum: u16::from_be_bytes(value.get(16..=17).ok_or(())?.try_into().map_err(|_| ())?),
            urgent: u16::from_be_bytes(value.get(18..=19).ok_or(())?.try_into().map_err(|_| ())?),
            options,
            head,
            data: value.get(head_len..).ok_or(())?,
        })
    }
}

/// Represents the types of data that a tcp packet can contain
#[derive(Debug)]
pub enum IpPacketData<'a> {
    /// Internet control message protocol
    Icmp(&'a [u8]),
    /// Internet group management protocol
    Igmp(&'a [u8]),
    /// Transmission control protocol
    Tcp(TcpPacket<'a>),
    /// User datagram protocol
    Udp(UdpPacketReference<'a>),
    /// Ipv6 encapsulated packet
    Ipv6Encapsulated(&'a [u8]),
    /// open shortest path first
    Ospf(&'a [u8]),
    /// stream control transmission protocol
    Sctp(&'a [u8]),
    /// Unknown protocol
    Unknown(&'a [u8]),
}

/// Defines the layout of an ipv4 packet header
#[derive(Debug, Default)]
pub struct Ipv4PacketHeader {
    /// Packet version, actually 4 bits
    version: u8,
    /// The header size in number of u32
    header_size: u8,
    /// differentiated services code point (6 bits)
    dscp: u8,
    /// explicit congestion notification (2 bits)
    ecn: u8,
    /// Total length of the packet, including the header. Valid values are 20..=65535
    total_length: u16,
    /// identification for id of a single ip datagram
    id: u16,
    /// flags regarding fragmentation
    flags: u8,
    /// fragment offset
    fragment_offset: u16,
    /// time to live
    ttl: u8,
    /// transport layer protocol
    protocol: u8,
    /// header chuecksum
    checksum: u16,
    /// The source ip address
    source: u32,
    /// The destination ip address
    destination: u32,
    /// The packet options
    options: [u32; 10],
}

impl Ipv4PacketHeader {
    /// Put the fixed twenty bytes of the header into the given chunk of data.
    ///
    /// The buffer must be at least twenty bytes. The checksum field is left zero, because it is
    /// only known once the options have been placed.
    pub fn construct_header_without_checksum(&self, d: &mut [u8]) {
        d[0] = (self.version << 4) | (self.header_size & 0xF);
        d[1] = (self.dscp << 2) | (self.ecn & 0x3);
        d[2..=3].copy_from_slice(&self.total_length.to_be_bytes());
        d[4..=5].copy_from_slice(&self.id.to_be_bytes());
        let b = ((self.flags as u16) << 13) | self.fragment_offset;
        d[6..=7].copy_from_slice(&b.to_be_bytes());
        d[8] = self.ttl;
        d[9] = self.protocol;
        d[10..=11].copy_from_slice(&0u16.to_be_bytes());
        d[12..=15].copy_from_slice(&self.source.to_be_bytes());
        d[16..=19].copy_from_slice(&self.destination.to_be_bytes());
    }

    /// Add the header to the given packet
    ///
    /// The checksum covers the whole header, including the source and destination addresses, which
    /// is why the header is assembled in one buffer before it is copied into the packet.
    pub fn add_to_packet(&mut self, rp: &mut RawEthernetPacket) -> Result<(), ()> {
        // The header length is four bits wide, and the fixed part is five words.
        self.header_size = self.header_size.clamp(5, 15);
        let header_len = self.header_size as usize * 4;
        let mut header = [0u8; 60];
        self.construct_header_without_checksum(&mut header);
        for (i, option) in self
            .options
            .iter()
            .take(self.header_size as usize - 5)
            .enumerate()
        {
            header[20 + i * 4..24 + i * 4].copy_from_slice(&option.to_be_bytes());
        }
        self.checksum = ipv4_header_checksum(&header[..header_len]);
        header[10..=11].copy_from_slice(&self.checksum.to_be_bytes());
        rp.push_data(&header[..header_len])
    }
}

impl TryFrom<&[u8]> for Ipv4PacketHeader {
    type Error = ();
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        let first = *value.get(0).ok_or(())?;
        let version = first >> 4;
        let header_size = first & 0xf;
        if version != 4 {
            return Err(());
        }
        // Fewer than five words cannot hold a header, and the field is only four bits wide.
        if !(5..=15).contains(&header_size) {
            return Err(());
        }
        let mut options: [u32; 10] = [0; 10];
        if header_size > 5 {
            // take() bounds the index into the fixed size array. Without it a header claiming
            // fifteen words on a buffer that long would write past the end of options.
            for (i, c) in value
                .get(20..)
                .ok_or(())?
                .chunks_exact(4)
                .enumerate()
                .take(header_size as usize - 5)
            {
                let u: u32 = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
                options[i] = u;
            }
        }
        Ok(Self {
            version,
            header_size,
            dscp: value.get(1).ok_or(())? >> 2,
            ecn: value.get(1).ok_or(())? & 3,
            total_length: u16::from_be_bytes([*value.get(2).ok_or(())?, *value.get(3).ok_or(())?]),
            id: u16::from_be_bytes([*value.get(4).ok_or(())?, *value.get(5).ok_or(())?]),
            flags: value.get(6).ok_or(())? >> 5,
            fragment_offset: u16::from_be_bytes([
                *value.get(6).ok_or(())?,
                *value.get(7).ok_or(())?,
            ]) & 0x1FFF,
            ttl: *value.get(8).ok_or(())?,
            protocol: *value.get(9).ok_or(())?,
            checksum: u16::from_be_bytes([*value.get(10).ok_or(())?, *value.get(11).ok_or(())?]),
            source: u32::from_be_bytes([
                *value.get(12).ok_or(())?,
                *value.get(13).ok_or(())?,
                *value.get(14).ok_or(())?,
                *value.get(15).ok_or(())?,
            ]),
            destination: u32::from_be_bytes([
                *value.get(16).ok_or(())?,
                *value.get(17).ok_or(())?,
                *value.get(18).ok_or(())?,
                *value.get(19).ok_or(())?,
            ]),
            options,
        })
    }
}

/// An ip version 4 packet
#[derive(Debug)]
pub struct Ipv4Packet<'a> {
    /// The packet header
    header: Ipv4PacketHeader,
    /// The packet data
    data: IpPacketData<'a>,
}

impl<'a> TryFrom<&'a [u8]> for Ipv4Packet<'a> {
    type Error = ();
    fn try_from(value: &'a [u8]) -> Result<Self, Self::Error> {
        let header = Ipv4PacketHeader::try_from(value)?;
        let data_start = header.header_size as usize * 4;
        // Both the header length and the total length come from the packet, so neither may be
        // subtracted from the other blindly, and the result is checked against what arrived.
        let data_length = (header.total_length as usize)
            .checked_sub(data_start)
            .ok_or(())?;
        let raw_data = value.get(data_start..data_start + data_length).ok_or(())?;
        // The device is not asked to verify checksums on receive, so the header is checked here.
        // A header carrying a correct checksum sums to zero.
        if ipv4_header_checksum(value.get(..data_start).ok_or(())?) != 0 {
            return Err(());
        }
        let data = match header.protocol {
            1 => IpPacketData::Icmp(raw_data),
            2 => IpPacketData::Igmp(raw_data),
            6 => {
                let p = raw_data.try_into();
                if p.is_err() {
                    net_print_sync!("Failed to decode tcp packet\r\n");
                }
                IpPacketData::Tcp(p?)
            }
            17 => IpPacketData::Udp(raw_data.try_into()?),
            41 => IpPacketData::Ipv6Encapsulated(raw_data),
            89 => IpPacketData::Ospf(raw_data),
            132 => IpPacketData::Sctp(raw_data),
            _ => IpPacketData::Unknown(raw_data),
        };
        Ok(Self { header, data })
    }
}

/// THe format of an address resolution packet
#[derive(Debug)]
pub struct AddressResolutionProtocolPacket<'a> {
    /// The hardware type
    htype: u16,
    /// protocol type
    ptype: u16,
    /// The length of a hardware address
    address_length: u8,
    /// The length of the protocol address
    protocol_length: u8,
    /// The operation for the sender of the packet
    operation: u16,
    /// The sender hardware address
    sender_hardware_address: &'a [u8],
    /// The sender protocol address
    sender_protocol_address: &'a [u8],
    /// The target hardware address
    target_hardware_address: &'a [u8],
    /// The target protocol address
    target_protocol_address: &'a [u8],
}

impl<'a> AddressResolutionProtocolPacket<'a> {
    /// Get the ip address in ip format
    pub fn get_sender_protocol_address(&self) -> Option<core::net::IpAddr> {
        if self.ptype != 0x0800 {
            return None;
        }
        // The address length comes from the packet, so it is not assumed to be long enough.
        let octets: [u8; 4] = self.sender_protocol_address.get(..4)?.try_into().ok()?;
        Some(core::net::IpAddr::from(octets))
    }

    /// Get the ethernet mac address of the sender
    pub fn get_sender_mac_address(&self) -> Option<MacAddress> {
        if self.htype != 1 {
            return None;
        }
        let mut address = [0; 6];
        address.copy_from_slice(self.sender_hardware_address.get(..6)?);
        Some(MacAddress { address })
    }

    /// Build the packet ontop of an ethernet layer
    ///
    /// The frame goes to the destination address of `layer`, which is the broadcast address for a
    /// request and the address of the station that asked for a reply.
    pub async fn send_raw_packet(&self, layer: &EthernetLayer, rp: &mut RawEthernetPacket) {
        layer
            .send_raw_packet(
                0x0806,
                rp,
                |_h| {},
                |rp| {
                    self.build_packet(rp);
                },
            )
            .await;
    }

    /// Build the packet ontop of an ethernet layer without waiting for room to transmit it.
    ///
    /// Returns [false] when the frame was dropped because the adapter's transmit queue was full.
    /// The code answering incoming traffic uses this so that a stalled transmitter cannot stall
    /// reception with it.
    pub fn try_send_raw_packet(&self, layer: &EthernetLayer, rp: &mut RawEthernetPacket) -> bool {
        layer.try_send_raw_packet(
            0x0806,
            rp,
            |_h| {},
            |rp| {
                self.build_packet(rp);
            },
        )
    }

    /// construct a packet in the specified raw packet
    fn build_packet(&self, rp: &mut RawEthernetPacket) {
        // Every field goes through push_data, which reports a packet that does not fit instead of
        // indexing past the end of the buffer on an address length read off the wire.
        let _ = rp.push_data(&self.htype.to_be_bytes());
        let _ = rp.push_data(&self.ptype.to_be_bytes());
        let _ = rp.push_data(&[self.address_length, self.protocol_length]);
        let _ = rp.push_data(&self.operation.to_be_bytes());
        let _ = rp.push_data(self.sender_hardware_address);
        let _ = rp.push_data(self.sender_protocol_address);
        let _ = rp.push_data(self.target_hardware_address);
        let _ = rp.push_data(self.target_protocol_address);
    }
}

impl<'a> TryFrom<&'a [u8]> for AddressResolutionProtocolPacket<'a> {
    type Error = ();
    fn try_from(value: &'a [u8]) -> Result<Self, Self::Error> {
        let hlength = *value.get(4).ok_or(())? as usize;
        let plength = *value.get(5).ok_or(())? as usize;
        let mut offset = 8;
        // The two length fields are read from the packet, so each address has to be checked to be
        // present rather than sliced out blindly.
        let sha = value.get(offset..offset + hlength).ok_or(())?;
        offset += hlength;
        let spa = value.get(offset..offset + plength).ok_or(())?;
        offset += plength;
        let tha = value.get(offset..offset + hlength).ok_or(())?;
        offset += hlength;
        let tpa = value.get(offset..offset + plength).ok_or(())?;
        Ok(Self {
            htype: be16(value, 0)?,
            ptype: be16(value, 2)?,
            address_length: hlength as u8,
            protocol_length: plength as u8,
            operation: be16(value, 6)?,
            sender_hardware_address: sha,
            sender_protocol_address: spa,
            target_hardware_address: tha,
            target_protocol_address: tpa,
        })
    }
}

/// The vaious types of packets that can exist
#[derive(Debug)]
pub enum PacketReference<'a> {
    /// An ip version 4 packet
    Ipv4(Ipv4Packet<'a>),
    /// Address resolution protocol
    Arp(AddressResolutionProtocolPacket<'a>),
    /// The packet type is unknown, but here is the data anyways, have fun!
    Unknown(&'a [u8]),
}

/// Represents a decoded ethernet frame
#[derive(Debug)]
pub struct EthernetFrame<'a> {
    /// The header
    header: EthernetFrameHeader,
    /// The packet contents
    contents: PacketReference<'a>,
}

/// Represents a received ethernet frame
#[derive(Debug)]
#[allow(unused)]
pub struct RawEthernetFrame<'a> {
    /// The header
    header: EthernetFrameHeader,
    /// The actual packet data.
    ///
    /// There is no frame checksum here: the device is programmed to strip it, so the payload runs
    /// to the end of the reported length.
    data: &'a [u8],
}

impl<'a> TryFrom<&'a RawEthernetFrame<'a>> for EthernetFrame<'a> {
    type Error = ();
    fn try_from(value: &'a RawEthernetFrame<'a>) -> Result<Self, Self::Error> {
        let data = value.data;
        Ok(match value.header.ethertype {
            0x0800 => Self {
                header: value.header.clone(),
                contents: PacketReference::Ipv4(Ipv4Packet::try_from(data)?),
            },
            0x0806 => Self {
                header: value.header.clone(),
                contents: PacketReference::Arp(data.try_into()?),
            },
            _ => Self {
                header: value.header.clone(),
                contents: PacketReference::Unknown(data),
            },
        })
    }
}

/// A raw ethernet packet received from a network card
#[derive(Clone, Copy)]
pub struct RawEthernetPacket {
    /// The contents of the packet
    data: [u8; MAX_RX_PACKET_SIZE],
    /// The actual length of the packet
    length: usize,
}

impl RawEthernetPacket {
    /// Push some data to the packet
    ///
    /// Fails without writing anything when the packet buffer is full, so that a caller that reports
    /// the failure is not left looking at a frame that is partly built. The size of a frame is
    /// derived from lengths that originate outside the kernel, so running out of room is reported
    /// rather than being allowed to index past the end of the buffer.
    pub fn push_data(&mut self, d: &[u8]) -> Result<(), ()> {
        let end = self.length.checked_add(d.len()).ok_or(())?;
        if end > MAX_RX_PACKET_SIZE {
            return Err(());
        }
        self.data[self.length..end].copy_from_slice(d);
        self.length = end;
        Ok(())
    }
}

impl<'a> TryFrom<&'a RawEthernetPacket> for RawEthernetFrame<'a> {
    type Error = ();
    fn try_from(value: &'a RawEthernetPacket) -> Result<Self, Self::Error> {
        doors_macros::todo_item!("Process 802.1q information present in frame");
        // The device strips the frame checksum before it reports a length, so only the ethernet
        // header has to be subtracted. Assuming the checksum is still present makes every payload
        // four bytes shorter than it is, which then fails to decode.
        if value.length < 14 {
            return Err(());
        }
        let d = value.data.get(0..6).ok_or(())?;
        let s = value.data.get(6..12).ok_or(())?;
        let header = EthernetFrameHeader {
            destination: d.into(),
            source: s.into(),
            vlan: None,
            ethertype: u16::from_be_bytes([
                *value.data.get(12).ok_or(())?,
                *value.data.get(13).ok_or(())?,
            ]),
        };
        let dat = value.data.get(14..value.length).ok_or(())?;
        Ok(Self { header, data: dat })
    }
}

impl core::fmt::Debug for RawEthernetPacket {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for i in 0..self.length {
            let d = self.data[i];
            f.write_str(&alloc::format!("{:x} ", d))?;
        }
        Ok(())
    }
}

impl RawEthernetPacket {
    /// Construct a new boxed empty packet, without allocating any memory on the stack
    ///
    /// The buffer is zeroed rather than left uninitialised, because a packet is copied by value on
    /// its way to the driver, and copying the unused tail of an uninitialised array is not
    /// something the compiler is allowed to be shown.
    pub fn new_box() -> alloc::boxed::Box<Self> {
        unsafe {
            let layout = alloc::alloc::Layout::new::<Self>();
            let ptr = alloc::alloc::alloc_zeroed(layout) as *mut Self;
            if ptr.is_null() {
                alloc::alloc::handle_alloc_error(layout);
            }
            (*ptr).length = 0;
            alloc::boxed::Box::from_raw(ptr)
        }
    }

    /// Copy the data into the packet for processing
    fn copy(&mut self, r: &[u8]) {
        self.data[0..r.len()].copy_from_slice(r);
        self.length = r.len();
    }
}

/// A local udp port bound for reception.
///
/// A listener receives the datagrams that arrive on [Self::port] and that [Self::peer] accepts, and
/// hands them to [Self::read_stream]. Because it owns a port, it is also the natural thing to reply
/// with: [Self::send_to] sends from the same port, so the answer reaches a peer as a reply to the
/// datagram it sent rather than as traffic from an unrelated one.
///
/// The port is released when the listener is dropped.
pub struct UdpListener {
    /// The port of this station the datagrams are delivered to.
    port: u16,
    /// The remote ends whose datagrams are delivered.
    peer: UdpPeer,
    /// The link layer replies are transmitted over, which also holds the transmit queue.
    ethernet: EthernetLayer,
    /// The ipv4 address of this station, placed in the source field of a reply.
    src: IpAddr,
    /// The receiver side of the datagrams this listener accepts.
    recv: StreamReader<UdpPacket>,
}

impl UdpListener {
    /// Bind `port` on this station, accepting the datagrams that arrive on it from a remote end
    /// matching `peer`.
    ///
    /// Only the address of this station is selected by the port, because there is one address: the
    /// kernel has no way to answer for another, and datagrams for an address it does not answer for
    /// are dropped before any listener is consulted.
    ///
    /// # Errors
    ///
    /// [UdpBindError::NoAdapter] when no adapter is registered yet, and [UdpBindError::PortInUse]
    /// when a listener already holds this port with this same filter.
    pub async fn bind(port: u16, peer: UdpPeer) -> Result<Self, UdpBindError> {
        let ethernet = default_ethernet().await.ok_or(UdpBindError::NoAdapter)?;
        Self::bound(ethernet, IpAddr::from(MY_IPV4_OCTETS), port, peer)
    }

    /// Take `port` for `peer` on a link layer the caller has already chosen.
    ///
    /// This is what [UdpLayer] binds with, so that both forms of endpoint register and release a
    /// binding in exactly the same way.
    fn bound(
        ethernet: EthernetLayer,
        src: IpAddr,
        port: u16,
        peer: UdpPeer,
    ) -> Result<Self, UdpBindError> {
        let c = new_stream(UDP_QUEUE_SIZE, 2);
        if !bind_port(port, peer, c.1) {
            return Err(UdpBindError::PortInUse(port));
        }
        Ok(Self {
            port,
            peer,
            ethernet,
            src,
            recv: c.0,
        })
    }

    /// The port of this station datagrams are received on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The remote ends whose datagrams are delivered to this listener.
    pub fn peer(&self) -> UdpPeer {
        self.peer
    }

    /// The datagrams accepted for this binding, in the order they arrived.
    pub fn read_stream(&self) -> &StreamReader<UdpPacket> {
        &self.recv
    }

    /// Send `data` to `dest`:`dest_port` from this listener's port.
    ///
    /// The address and port to reply to are on the datagram that arrived: see
    /// [UdpPacket::source_address] and [UdpPacket::source_port].
    ///
    /// # Errors
    ///
    /// [UdpSendError::PayloadTooLong] if the datagram does not fit in one frame,
    /// [UdpSendError::NotIpv4] if `dest` is not an ipv4 address, and
    /// [UdpSendError::NoLinkAddress] if the arp requests for `dest` go unanswered.
    pub async fn send_to(
        &self,
        dest: IpAddr,
        dest_port: u16,
        data: &[u8],
    ) -> Result<(), UdpSendError> {
        let ipv4 = Ip4Layer::new(self.ethernet.clone(), dest, self.src);
        send_payload(&ipv4, self.port, dest_port, data).await
    }
}

impl Drop for UdpListener {
    fn drop(&mut self) {
        // Releasing the binding is what allows the port to be taken again, both by [bind_port] and
        // by [allocate_source_port].
        unbind_port(self.port, self.peer);
    }
}

/// For sending and receiving udp frames with one destination
pub struct UdpLayer {
    /// The bound port, which receives everything sent to it, and transmits anything sent elsewhere.
    listener: UdpListener,
    /// The ipv4 layer the datagrams are carried over
    ipv4: Ip4Layer,
    /// The port datagrams are sent to
    destin: u16,
}

impl UdpLayer {
    /// Construct a new layer for sending packets
    ///
    /// Returns [None] when `source` is already bound with the filter this kind of endpoint uses.
    /// Silently sharing a binding would deliver this layer's traffic to whoever bound it first, and
    /// leave the reader handed back here attached to a queue nothing writes to.
    pub fn new(ipv4: Ip4Layer, source: u16, destin: u16) -> Option<Self> {
        let listener = UdpListener::bound(
            ipv4.ethernet.clone(),
            ipv4.src,
            source,
            // A layer built for a destination receives everything sent to its port, as it always
            // has: the destination is where its traffic goes, not a limit on who may write to it.
            // A listener that wants one peer's traffic only is a [UdpListener].
            UdpPeer::Any,
        )
        .ok()?;
        Some(Self {
            listener,
            ipv4,
            destin,
        })
    }

    /// The datagrams sent to this layer's source port.
    pub fn read_stream(&self) -> &StreamReader<UdpPacket> {
        self.listener.read_stream()
    }

    /// The port datagrams are sent from, which is also the port [Self::read_stream] delivers to.
    pub fn source_port(&self) -> u16 {
        self.listener.port()
    }

    /// Send the specified data in a udp packet
    ///
    /// Use [Self::send] instead when the difference between a datagram that went out and one that
    /// was dropped has to be reported. A drop is still logged when extra kernel logging is on.
    pub async fn send_data(&self, d: &[u8]) {
        if let Err(e) = self.send(d).await {
            net_print!("Dropped a udp datagram: {e}\r\n");
        }
    }

    /// Send the specified data in a udp packet, reporting why it could not be sent.
    ///
    /// # Errors
    ///
    /// [UdpSendError::PayloadTooLong] if the datagram does not fit in one frame,
    /// [UdpSendError::NotIpv4] if the destination is not an ipv4 address, and
    /// [UdpSendError::NoLinkAddress] if the arp requests for it go unanswered.
    pub async fn send(&self, d: &[u8]) -> Result<(), UdpSendError> {
        send_payload(&self.ipv4, self.listener.port(), self.destin, d).await
    }

    /// Send `data` to `dest`:`dest_port` rather than to the destination this layer was built for.
    ///
    /// Useful for answering a datagram read from [Self::read_stream] with a reply that goes
    /// somewhere other than the peer this layer sends to in general; the datagram carries both the
    /// address ([UdpPacket::source_address]) and the port ([UdpPacket::source_port]) to answer to.
    ///
    /// # Errors
    ///
    /// The errors of [UdpListener::send_to].
    pub async fn send_to(
        &self,
        dest: IpAddr,
        dest_port: u16,
        d: &[u8],
    ) -> Result<(), UdpSendError> {
        self.listener.send_to(dest, dest_port, d).await
    }

    /// Send some data in an ethernet packet
    ///
    /// `f` fills in the udp header and returns the number of payload bytes that `g` will append.
    /// That length is used both for the checksum and for the room check, so `g` must not append
    /// more than `f` reports.
    ///
    /// # Errors
    ///
    /// [UdpSendError::PayloadTooLong] if the datagram `f` and `g` describe does not fit in one
    /// frame, and the errors of [Ip4Layer::send_raw_packet].
    pub async fn send_raw_packet<
        F: FnMut(&mut UdpPacketHeader) -> u16,
        G: FnMut(&mut RawEthernetPacket),
    >(
        &self,
        rp: &mut RawEthernetPacket,
        f: F,
        g: G,
    ) -> Result<(), UdpSendError> {
        send_datagram(&self.ipv4, self.listener.port(), self.destin, rp, f, g).await
    }
}

/// Assemble one udp datagram and hand it to the adapter behind `ipv4`.
///
/// `f` fills in the parts of the udp header that this function does not set, and returns the number
/// of payload bytes `g` appends; that length is used for both the checksum and the room check, so
/// `g` must not append more than `f` reports.
///
/// # Errors
///
/// [UdpSendError::PayloadTooLong] when the datagram is longer than one frame can carry, and
/// whatever [Ip4Layer::send_raw_packet] reports.
async fn send_datagram<F: FnMut(&mut UdpPacketHeader) -> u16, G: FnMut(&mut RawEthernetPacket)>(
    ipv4: &Ip4Layer,
    source: u16,
    destination: u16,
    rp: &mut RawEthernetPacket,
    mut f: F,
    mut g: G,
) -> Result<(), UdpSendError> {
    let mut header = UdpPacketHeader::default();
    let len = f(&mut header);
    // The udp length field covers the header and the payload together.
    let Some(datagram_len) = len.checked_add(8) else {
        return Err(UdpSendError::PayloadTooLong(usize::from(len)));
    };
    if usize::from(datagram_len) + IP_FRAME_HEADER_BYTES > MAX_FRAME_SIZE {
        // What is reported is the payload on its own, which `datagram_len` includes a header of.
        return Err(UdpSendError::PayloadTooLong(usize::from(datagram_len - 8)));
    }
    header.source = source;
    header.destination = destination;
    header.length = datagram_len;
    header.checksum = 0;
    ipv4.send_raw_packet(
        |ipv4| {
            ipv4.protocol = 17;
            datagram_len
        },
        |rp| {
            // The checksum covers the payload, which is not in the packet yet, so the
            // header is written with a zero checksum field and patched once `g` has run.
            let udp_start = rp.length;
            header.make_raw_packet(rp);
            g(rp);
            let checksum = udp_checksum(rp, udp_start, ipv4.src, ipv4.dest);
            if let Some(slot) = rp.data.get_mut(udp_start + 6..udp_start + 8) {
                slot.copy_from_slice(&checksum.to_be_bytes());
            }
        },
        rp,
    )
    .await
}

/// [send_datagram] for a datagram whose payload is exactly `data`.
async fn send_payload(
    ipv4: &Ip4Layer,
    source: u16,
    destination: u16,
    data: &[u8],
) -> Result<(), UdpSendError> {
    let Ok(length) = u16::try_from(data.len()) else {
        return Err(UdpSendError::PayloadTooLong(data.len()));
    };
    let mut rp = RawEthernetPacket::new_box();
    send_datagram(
        ipv4,
        source,
        destination,
        &mut rp,
        |_| length,
        // A payload that cannot be checked against the frame size here is caught by
        // [send_datagram] before anything is written, and [RawEthernetPacket::push_data] refuses to
        // write past the end of the buffer in any case.
        |rp| {
            let _ = rp.push_data(data);
        },
    )
    .await
}

/// The number used in an ipv4 header for an address, or [None] if it is not an ipv4 address.
fn header_address(value: IpAddr) -> Option<u32> {
    Some(u32::from_be_bytes(v4_octets(value)?))
}

/// Find the link address of the destination of an ip layer, asking for it with arp if needed.
///
/// Returns [None] if the address cannot be resolved within [ARP_REQUEST_TRIES] requests, so that
/// the caller drops the packet instead of waiting forever for a reply that is not coming.
async fn resolve_mac_address(ip: &Ip4Layer) -> Option<MacAddress> {
    // The request below advertises four byte protocol addresses, which an ipv6 address does not
    // fit into.
    let (src_octets, dest_octets) = match (v4_octets(ip.src), v4_octets(ip.dest)) {
        (Some(src), Some(dest)) => (src, dest),
        _ => return None,
    };
    // A request is broadcast, so it cannot go out over the ip layer's own ethernet layer, whose
    // destination is the very address being resolved. Its source has to be this station's real
    // address rather than a broadcast address, because the peer records the pair in its own table.
    let arp_layer = EthernetLayer::new(
        MacAddress::broadcast(),
        ip.ethernet.src,
        ip.ethernet.sender.clone(),
    );
    let request = AddressResolutionProtocolPacket {
        htype: 1,
        ptype: 0x0800,
        address_length: 6,
        protocol_length: 4,
        operation: 1,
        sender_hardware_address: &arp_layer.src.address,
        sender_protocol_address: &src_octets,
        target_hardware_address: &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        target_protocol_address: &dest_octets,
    };
    for _try in 0..ARP_REQUEST_TRIES {
        if let Some(mac) = lookup_mac(ip.dest) {
            return Some(mac);
        }
        net_print!("Requesting the link address of {}\r\n", ip.dest);
        let mut rp = RawEthernetPacket::new_box();
        request.send_raw_packet(&arp_layer, &mut rp).await;
        // The answer is watched for rather than slept through. The receive task records it whenever
        // it reaches that frame, and a waiter that looks at each pass learns of it immediately
        // instead of at the end of a delay picked for a differently loaded machine.
        if wait_for_ms(ARP_REQUEST_RETRY_MS, || lookup_mac(ip.dest).is_some()).await {
            return lookup_mac(ip.dest);
        }
    }
    // One last look for a reply that arrived during the final wait of the final attempt.
    lookup_mac(ip.dest)
}

/// Look up a recorded link address
fn lookup_mac(dest: IpAddr) -> Option<MacAddress> {
    IP_TO_MAC_TABLE.sync_lock().get(&dest).copied()
}

/// For sending and receiving ipv4 frames
pub struct Ip4Layer {
    /// The ethernet layer the ipv4 packets are carried over
    ethernet: EthernetLayer,
    /// The ip address packets are sent to
    dest: core::net::IpAddr,
    /// The ip address packets are sent from
    src: core::net::IpAddr,
}

impl Ip4Layer {
    /// Build a new ipv4 layer
    pub fn new(ethernet: EthernetLayer, dest: core::net::IpAddr, src: core::net::IpAddr) -> Self {
        Self {
            ethernet,
            dest,
            src,
        }
    }

    /// Send some data in an ethernet packet
    ///
    /// `f` fills in the rest of the ipv4 header and returns the number of bytes that `g` appends
    /// after it.
    ///
    /// # Errors
    ///
    /// [UdpSendError::NotIpv4] when either address is not an ipv4 address, and
    /// [UdpSendError::NoLinkAddress] when the destination cannot be resolved. Both mean that nothing
    /// was transmitted.
    pub async fn send_raw_packet<
        F: FnMut(&mut Ipv4PacketHeader) -> u16,
        G: FnMut(&mut RawEthernetPacket),
    >(
        &self,
        mut f: F,
        mut g: G,
        rp: &mut RawEthernetPacket,
    ) -> Result<(), UdpSendError> {
        let mut header = Ipv4PacketHeader::default();
        let (source, destination) = match (header_address(self.src), header_address(self.dest)) {
            (Some(source), Some(destination)) => (source, destination),
            _ => {
                net_print!("Dropping packet, only ipv4 can be sent\r\n");
                return Err(UdpSendError::NotIpv4);
            }
        };
        // The lock on the address table is never held across this await, and the resolved address
        // is what the frame is actually sent to.
        let dest_mac = match resolve_mac_address(self).await {
            Some(mac) => mac,
            None => {
                net_print!("Dropping packet, no link address for {}\r\n", self.dest);
                return Err(UdpSendError::NoLinkAddress(self.dest));
            }
        };
        header.version = 4;
        header.header_size = 5;
        header.source = source;
        header.destination = destination;
        header.ttl = 40;
        header.total_length = f(&mut header) + header.header_size as u16 * 4;
        frame_print!("Ip4 header {:?}\r\n", header);
        self.ethernet
            .send_raw_packet(
                0x0800,
                rp,
                |h| h.destination = dest_mac,
                |rp| {
                    if header.add_to_packet(rp).is_err() {
                        net_print_sync!("Dropping packet, the ip header did not fit\r\n");
                        return;
                    }
                    g(rp);
                },
            )
            .await;
        // The frame has been handed to the transmit queue once the call above returns. The one way
        // out of it that does not send anything, an ipv4 header that does not fit in the packet
        // buffer, is unreachable for callers that checked the frame size as [MAX_FRAME_SIZE]
        // requires, and is reported by the message above rather than by the result.
        Ok(())
    }
}

/// For sending and receiving raw ethernet frames
#[derive(Clone)]
pub struct EthernetLayer {
    /// The mac address packets are sent to
    dest: MacAddress,
    /// The mac address packets are sent from
    src: MacAddress,
    /// The sender to send packets with
    sender: IrqStreamWriter<RawEthernetPacket>,
}

impl EthernetLayer {
    /// Build a new ethernet layer
    pub fn new(
        dest: MacAddress,
        src: MacAddress,
        sender: IrqStreamWriter<RawEthernetPacket>,
    ) -> Self {
        Self { dest, src, sender }
    }

    /// Send some data in an ethernet packet after constructing it
    /// # Arguments
    /// * t: The ethertype value for the ethernet frame header
    /// * rp - The RawEthernetPacket to build the packet with
    /// * f - The closure used to optionally modify the ethernet frame header
    /// * g - The closure used to append the data to the packet
    pub async fn send_raw_packet<
        F: FnMut(&mut EthernetFrameHeader),
        G: FnMut(&mut RawEthernetPacket),
    >(
        &self,
        t: u16,
        rp: &mut RawEthernetPacket,
        mut f: F,
        mut g: G,
    ) {
        let mut header = EthernetFrameHeader {
            destination: self.dest,
            source: self.src,
            vlan: None,
            ethertype: t,
        };
        f(&mut header);
        header.add_to_packet(rp);
        g(rp);
        // No frame checksum is appended here. The drivers set the insert-fcs bit on the transmit
        // descriptor, so the hardware adds a correct one; appending bytes on top of that would put
        // four bytes the receiver cannot account for at the end of every frame.
        self.sender.write(*rp).await;
        frame_print_sync!("QUEUED A PACKET TO SEND\r\n");
    }

    /// Send a frame without waiting for room on the adapter's transmit queue.
    ///
    /// Builds the frame exactly as [Self::send_raw_packet] does, and returns [false] when there
    /// was nowhere to queue it. Used by the receive path, which serves every port and every arp
    /// request in one task and cannot afford to wait on the transmitter.
    pub fn try_send_raw_packet<
        F: FnMut(&mut EthernetFrameHeader),
        G: FnMut(&mut RawEthernetPacket),
    >(
        &self,
        t: u16,
        rp: &mut RawEthernetPacket,
        mut f: F,
        mut g: G,
    ) -> bool {
        let mut header = EthernetFrameHeader {
            destination: self.dest,
            source: self.src,
            vlan: None,
            ethertype: t,
        };
        f(&mut header);
        header.add_to_packet(rp);
        g(rp);
        self.sender.try_write(*rp).is_ok()
    }
}
