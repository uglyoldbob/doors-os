//! The transmission control protocol, carried over the ipv4 layer in [super].
//!
//! A small, purpose built tcp intended to give the kernel a reliable byte stream, most importantly
//! so that the gdbstub in [crate::gdbstub] can talk to a debugger over the network adapter rather
//! than a serial line. It implements the server side of the handshake, in order delivery with
//! acknowledgements, stop and wait transmission with retransmission, and close in both directions.
//! It leaves out pipelined windows, delayed acknowledgement, congestion control, and time wait,
//! none of which a single debugger session needs.
//!
//! Each connection is its own task, like the receive loop in [super::receive_packets], and that
//! task owns all connection state, so nothing is shared behind a lock across an await. The receive
//! task hands a segment to a connection by writing it to a bounded queue ([super] calls
//! [dispatch]); the application talks to the task through two more queues. The tcp checksum is
//! computed here in software through [super::tcp_checksum], as the drivers do not insert it, and is
//! verified in [super] before [dispatch] is called.

use core::net::IpAddr;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use core::task::{Context, Poll};

use alloc::boxed::Box;
use alloc::collections::btree_map::{BTreeMap, Entry};
use alloc::collections::VecDeque;
use alloc::sync::Arc;

use futures::{Stream, StreamExt};

use crate::{new_stream, AsyncLockedArc, StreamReader, StreamWriter};

use super::{
    deadline_after_ms, default_ethernet, reached, EthernetLayer, Ip4Layer, RawEthernetPacket,
    TcpPacket, MY_IPV4_OCTETS,
};

/// One received byte, or the end of the connection.
///
/// The finish flag has no byte representation, so the end of received data is signalled with
/// [Received::End] rather than a value the reader could not tell from real data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// One byte of received data.
    Data(u8),
    /// No more data will arrive; the peer closed the connection or it was reset.
    End,
}

/// The finish flag.
const FIN: u8 = 0x01;
/// The synchronize flag.
const SYN: u8 = 0x02;
/// The reset flag.
const RST: u8 = 0x04;
/// The push flag.
const PSH: u8 = 0x08;
/// The acknowledge flag.
const ACK: u8 = 0x10;

/// The largest tcp payload put in one segment, so no segment needs ip fragmentation.
const MSS: usize = 1460;
/// The size of the queue of segments waiting to be handled by one connection.
const INBOUND_QUEUE_SIZE: usize = 64;
/// The size of the queue of bytes written but not transmitted, which must exceed the largest reply
/// the application builds in one synchronous go.
///
/// The gdbstub is the application that comes closest: it writes a whole reply without yielding, and
/// escapes every `$`, `}` and `#` in it on the way out, so the bytes it puts on the connection are
/// up to twice its packet buffer. [crate::gdbstub] sizes that buffer so that this queue holds the
/// worst case with room to spare, because a write this queue refuses ends the debug session.
///
/// The count cannot simply be raised to make that easier. A queue is a `crossbeam` array queue,
/// whose slots carry an atomic stamp next to the value, so a byte of capacity costs sixteen of them:
/// this queue is 128 KB and the received one below is 64 KB, and both belong to every connection.
/// Machines like the 8 MB one the generated qemu line asks for cannot spare much more than that per
/// connection, which is what these numbers were too large for.
const SEND_QUEUE_SIZE: usize = 8192;
/// The size of the queue of received bytes waiting to be read.
///
/// The debugger's requests are bounded by the same packet buffer as the replies, and a queue full of
/// unread bytes only means the receive window closes until the application reads them.
const RECEIVE_QUEUE_SIZE: usize = 4096;
/// The receive window advertised to the peer, which matches the buffering above.
const ADVERTISED_WINDOW: u16 = RECEIVE_QUEUE_SIZE as u16;
/// The size of the queue of connections waiting to be accepted.
const ACCEPT_QUEUE_SIZE: usize = 8;
/// The size of the queue a dropped [TcpStream] signals its connection task on.
///
/// One element is enough and it is never drained in bulk: the task only needs to wake, and the flag
/// the stream already cleared tells it why.
const HANGUP_QUEUE_SIZE: usize = 1;
/// Milliseconds an unacknowledged segment waits for an answer before it is retransmitted.
///
/// Measured against a counter rather than counted in scheduler yields, for the reason given on the
/// arp wait in the parent module: a yield count lasts however long the other tasks happen to be
/// busy, so on a quiet machine the retransmission clock that used to be counted this way fired
/// every few hundred microseconds and spent all eight retries before a peer could notice the
/// segment at all. Where a machine offers no counter, [reached] falls back to a yield count, which
/// errs towards retrying sooner.
const RTO_MS: u64 = 200;
/// Times an unacknowledged segment is retransmitted before the connection is dropped.
const MAX_RETRIES: u32 = 8;
/// The first ephemeral local port for an active open.
const FIRST_SOURCE_PORT: u16 = 49152;

lazy_static::lazy_static! {
    /// Open connections, keyed by local port, remote address, and remote port, each holding the
    /// queue its task reads incoming segments from. The local address is omitted because this
    /// station has exactly one ipv4 address.
    static ref TCP_CONNECTIONS: AsyncLockedArc<BTreeMap<ConnKey, StreamWriter<Segment>>> =
        AsyncLockedArc::new(BTreeMap::new());
    /// Ports being listened on, each holding the queue that listener reads requests from.
    static ref TCP_LISTENERS: AsyncLockedArc<BTreeMap<u16, StreamWriter<Segment>>> =
        AsyncLockedArc::new(BTreeMap::new());
    /// The next ephemeral local port to try.
    static ref NEXT_SOURCE_PORT: AtomicU16 = AtomicU16::new(FIRST_SOURCE_PORT);
}

/// The initial sequence number for the next connection.
static NEXT_ISN: AtomicU32 = AtomicU32::new(1);

/// The identity of a connection in the dispatch tables.
type ConnKey = (u16, IpAddr, u16);

/// Why a port could not be bound for listening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpError {
    /// No network adapter is registered yet, which is normally worth retrying.
    NoAdapter,
    /// Another listener already holds this port.
    PortInUse(u16),
    /// Every ephemeral port is taken, so an active open has nowhere to send from.
    NoSourcePort,
}

impl core::fmt::Display for TcpError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            TcpError::NoAdapter => f.write_str("no network adapter is registered"),
            TcpError::PortInUse(port) => write!(f, "port {port} is already being listened on"),
            TcpError::NoSourcePort => f.write_str("no free tcp source port"),
        }
    }
}

/// A received segment, copied out of the frame it arrived in so it can cross a task boundary.
struct Segment {
    /// The address the segment was sent from.
    source: IpAddr,
    /// The port the segment was sent from.
    source_port: u16,
    /// The port of this station it arrived on.
    destination_port: u16,
    /// The sequence number.
    sequence: u32,
    /// The acknowledgement number.
    ack: u32,
    /// The control flags.
    flags: u8,
    /// The receive window the sender advertises.
    window: u16,
    /// The segment payload.
    payload: Box<[u8]>,
}

/// Route a received tcp segment to the connection or listener that should handle it.
///
/// Called by the receive task in [super] for a segment whose checksum was already verified. It
/// never waits: it finds the queue the segment belongs to and copies it there, dropping it when
/// there is no such queue or that queue is full. A segment matching an open connection goes there,
/// including a retransmitted synchronize once the handshake is registered; a synchronize with no
/// connection is offered to the listener for the port; anything else is dropped.
pub(crate) fn dispatch(source: IpAddr, seg: &TcpPacket) {
    let segment = Segment {
        source,
        source_port: seg.source,
        destination_port: seg.destination,
        sequence: seg.sequence,
        ack: seg.ack,
        flags: seg.flags,
        window: seg.window,
        payload: Box::from(seg.data),
    };
    let key = (segment.destination_port, source, segment.source_port);
    if let Some(queue) = TCP_CONNECTIONS.sync_lock().get(&key).cloned() {
        let _ = queue.try_write(segment);
        return;
    }
    if seg.flags & SYN != 0 && seg.flags & ACK == 0 {
        if let Some(queue) = TCP_LISTENERS
            .sync_lock()
            .get(&segment.destination_port)
            .cloned()
        {
            let _ = queue.try_write(segment);
        }
    }
}

/// Take an ephemeral local port no connection is using.
fn allocate_source_port() -> Option<u16> {
    let connections = TCP_CONNECTIONS.sync_lock();
    loop {
        let port = NEXT_SOURCE_PORT.fetch_add(1, Ordering::SeqCst);
        // The counter runs to the top of the address space and wraps to zero past it, so a port
        // below the first one means it wrapped and has to be restarted.
        if port < FIRST_SOURCE_PORT {
            NEXT_SOURCE_PORT.store(FIRST_SOURCE_PORT, Ordering::SeqCst);
            continue;
        }
        if !connections.keys().any(|(local, _, _)| *local == port) {
            return Some(port);
        }
    }
}

/// The next initial sequence number.
fn next_isn() -> u32 {
    NEXT_ISN.fetch_add(64000, Ordering::SeqCst)
}

/// A port this station listens on for incoming tcp connections.
///
/// Dropping the listener releases the port.
pub struct TcpListener {
    /// The local port accepted on.
    port: u16,
    /// Completed connections waiting for [TcpListener::accept].
    accept: StreamReader<TcpStream>,
}

impl TcpListener {
    /// Listen for incoming connections on `port`.
    ///
    /// # Errors
    ///
    /// [TcpError::NoAdapter] when no adapter is registered yet, and [TcpError::PortInUse] when the
    /// port is already being listened on.
    pub async fn bind(port: u16) -> Result<Self, TcpError> {
        if default_ethernet().await.is_none() {
            return Err(TcpError::NoAdapter);
        }
        let (request_reader, request_writer) = new_stream(INBOUND_QUEUE_SIZE, 2);
        match TCP_LISTENERS.sync_lock().entry(port) {
            Entry::Vacant(slot) => slot.insert(request_writer),
            Entry::Occupied(_) => return Err(TcpError::PortInUse(port)),
        };
        let (accept_reader, accept_writer) = new_stream(ACCEPT_QUEUE_SIZE, 2);
        crate::executor::spawn(listener_task(port, request_reader, accept_writer)).ok();
        Ok(Self {
            port,
            accept: accept_reader,
        })
    }

    /// The local port this listener is bound to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for the next peer to finish a handshake, and give up its connection.
    pub async fn accept(&mut self) -> TcpStream {
        self.accept
            .next()
            .await
            .expect("the listener task stopped with no way to accept connections")
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        TCP_LISTENERS.sync_lock().remove(&self.port);
    }
}

/// A connected tcp stream, the established side of a connection.
///
/// Bytes written through the [gdbstub::conn::Connection] implementation are transmitted by the
/// connection task; [TcpStream::read] hands back received bytes. Dropping it sends a finish: the
/// task servicing the connection is woken by [TcpStream::hangup] because no queue it reads can
/// otherwise tell it that the application has gone.
pub struct TcpStream {
    /// The queue the task reads transmitted bytes from.
    out: StreamWriter<u8>,
    /// The queue the task hands received bytes to the reader on.
    received: StreamReader<Received>,
    /// Whether the task still considers the connection live.
    alive: Arc<AtomicBool>,
    /// The queue the connection task waits on to learn that this stream has been dropped.
    hangup: StreamWriter<()>,
}

impl TcpStream {
    /// The next received thing, waiting until there is one. [Received::End] arrives after the peer
    /// closes, and further calls keep returning it.
    pub async fn read(&mut self) -> Received {
        if !self.alive.load(Ordering::SeqCst) {
            return Received::End;
        }
        self.received.next().await.unwrap_or(Received::End)
    }

    /// True while the connection task holds the connection open.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// The next received thing without waiting, or [None] when nothing has arrived.
    ///
    /// This is the non-blocking twin of [TcpStream::read]. It exists for a reader that has to look at
    /// this connection while it is also waiting for something else, which is what the gdbstub does:
    /// between looks at the kernel it checks whether the debugger has typed anything, and the byte it
    /// is checking for may never come.
    pub fn try_read(&mut self) -> Option<Received> {
        match self.received.get_next() {
            Some(item) => Some(item),
            // Nothing queued and the connection is gone: say so rather than reporting an empty wait,
            // which is what [TcpStream::read] would answer with.
            None if !self.alive.load(Ordering::SeqCst) => Some(Received::End),
            None => None,
        }
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        // The connection task may be parked waiting for a byte that will now never arrive, so it has
        // to be woken by something. Only this queue can do it: the flag above is invisible to a task
        // that is asleep, and dropping the write ends of the others says nothing, because the task
        // holds one of its own.
        let _ = self.hangup.try_write(());
    }
}

impl gdbstub::conn::Connection for TcpStream {
    type Error = ();

    fn write(&mut self, byte: u8) -> Result<(), Self::Error> {
        self.out.try_write(byte).map_err(|_| ())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Open a connection to `address`:`port` as the active side.
///
/// This exists so kernel code has an active open; the debugger uses [TcpListener]. It picks an
/// ephemeral local port, registers the connection, starts a task that performs the handshake and
/// runs the data loop, and hands back a stream at once. A connection the peer refuses or resets
/// never carries data, and reading the stream reports [Received::End].
///
/// # Errors
///
/// [TcpError::NoAdapter] when no adapter is registered yet, and [TcpError::NoSourcePort] when
/// every ephemeral port is taken.
pub async fn connect(address: IpAddr, port: u16) -> Result<TcpStream, TcpError> {
    let ethernet = default_ethernet().await.ok_or(TcpError::NoAdapter)?;
    let local_port = allocate_source_port().ok_or(TcpError::NoSourcePort)?;
    let local = IpAddr::from(MY_IPV4_OCTETS);
    let key = (local_port, address, port);
    let (segment_reader, segment_writer) = new_stream(INBOUND_QUEUE_SIZE, 2);
    let (out_reader, out_writer) = new_stream(SEND_QUEUE_SIZE, 2);
    let (received_reader, received_writer) = new_stream(RECEIVE_QUEUE_SIZE, 2);
    let (hangup_reader, hangup_writer) = new_stream::<()>(HANGUP_QUEUE_SIZE, 2);
    let alive = Arc::new(AtomicBool::new(true));
    match TCP_CONNECTIONS.sync_lock().entry(key) {
        Entry::Vacant(slot) => slot.insert(segment_writer),
        Entry::Occupied(_) => return Err(TcpError::PortInUse(local_port)),
    };
    crate::executor::spawn(connect_task(ConnectParams {
        local,
        local_port,
        remote: address,
        remote_port: port,
        key,
        iss: next_isn(),
        segment_reader,
        out_reader,
        out_writer: out_writer.clone(),
        received_writer,
        hangup_reader,
        alive: alive.clone(),
        ethernet,
    }))
    .ok();
    Ok(TcpStream {
        out: out_writer,
        received: received_reader,
        alive,
        hangup: hangup_writer,
    })
}

/// The active-open handshake and data loop, sharing [established] with the accept side.
struct ConnectParams {
    /// The address of this station.
    local: IpAddr,
    /// The ephemeral local port.
    local_port: u16,
    /// The remote address.
    remote: IpAddr,
    /// The remote port.
    remote_port: u16,
    /// The tuple registered for this connection.
    key: ConnKey,
    /// Our initial sequence number.
    iss: u32,
    /// The incoming segment queue.
    segment_reader: StreamReader<Segment>,
    /// The application's written byte queue read end.
    out_reader: StreamReader<u8>,
    /// A clone of the written byte queue write end, which the active side keeps for its own stream.
    out_writer: StreamWriter<u8>,
    /// The received byte queue write end.
    received_writer: StreamWriter<Received>,
    /// The queue the stream built in [connect] signals its drop on.
    hangup_reader: StreamReader<()>,
    /// Shared alive flag.
    alive: Arc<AtomicBool>,
    /// The link layer to send through.
    ethernet: EthernetLayer,
}

/// Perform the active handshake, then run the data loop on the stream [connect] already returned.
async fn connect_task(p: ConnectParams) {
    let iss = p.iss;
    let mut flow = Flow {
        owner: Owner {
            local_port: p.local_port,
            remote: p.remote,
            remote_port: p.remote_port,
            key: p.key,
            segment_reader: p.segment_reader,
            out_reader: p.out_reader,
            out_writer: p.out_writer,
            // The active side builds its stream in [connect], so this queue's reader is already
            // with the caller and the task keeps none of it.
            received_reader: None,
            received_writer: p.received_writer,
            alive: p.alive,
            hangup_reader: p.hangup_reader,
            // The active side's stream was built in [connect], so there is no stream to hand a write
            // end to here.
            hangup_writer: None,
        },
        ethernet: p.ethernet,
        local: p.local,
        rcv_nxt: 0,
        snd_una: iss,
        snd_next: iss.wrapping_add(1),
        peer_window: 1,
        send_buf: VecDeque::new(),
        in_flight: None,
        peer_done: false,
        fin_sent: false,
        finished: false,
    };
    // Send the synchronize that opens the connection, then repeat it on a clock until the peer
    // answers, exactly as `established` repeats data segments.
    //
    // Sending it once and then parking is not enough. The first synchronize is normally built
    // before the peer's link address is known, because the arp answer is only recorded some time
    // after the requests for it were made, so the one segment that would open the connection is
    // dropped by the ip layer and the wait below would never end: `connect` had already handed back
    // a stream, so nothing ever learned that the handshake had died. Retrying also covers the
    // ordinary reason a retransmission clock exists, which is a synchronize that was lost on the
    // wire.
    flow.transmit(SYN, iss, true, &[]).await;
    // Wait for a synchronize acknowledgement: it carries the peer's initial number, which sets the
    // first number we acknowledge, and its own synchronize has been seen.
    let mut spins = 0;
    let mut deadline = deadline_after_ms(RTO_MS);
    let mut retries = 0;
    loop {
        if !flow.owner.alive.load(Ordering::SeqCst) {
            finish(&mut flow);
            return;
        }
        // Taken without waiting, so that the clock below keeps running while nothing arrives.
        if let Some(seg) = flow.owner.segment_reader.get_next() {
            if seg.flags & RST != 0 {
                finish(&mut flow);
                return;
            }
            if seg.flags & (SYN | ACK) == (SYN | ACK) {
                flow.rcv_nxt = seg.sequence.wrapping_add(1);
                flow.peer_window = seg.window;
                if seg.ack.wrapping_sub(iss) >= 1 {
                    flow.snd_una = seg.ack;
                }
                break;
            }
        }
        spins += 1;
        if reached(deadline, spins) {
            spins = 0;
            deadline = deadline_after_ms(RTO_MS);
            retries += 1;
            if retries > MAX_RETRIES {
                // Nobody is answering. Close the connection so that the reader finds a finished
                // stream rather than waiting forever on a handshake that is not going to happen.
                finish(&mut flow);
                return;
            }
            flow.transmit(SYN, iss, true, &[]).await;
        }
        crate::executor::AsyncTask::yield_now().await;
    }
    flow.transmit(ACK, flow.snd_next, false, &[]).await;
    established(&mut flow).await;
    finish(&mut flow);
}

/// The listen side: turn connection requests for one port into established connections.
async fn listener_task(
    port: u16,
    mut requests: StreamReader<Segment>,
    accept: StreamWriter<TcpStream>,
) {
    while let Some(request) = requests.next().await {
        if request.flags & SYN == 0 || request.flags & ACK != 0 {
            continue;
        }
        accept_one(port, &request, &accept);
    }
}

/// Register a connection for one synchronize and start the task that carries it.
///
/// Returns without starting anything when the tuple is already taken, which keeps a retransmitted
/// synchronize from beginning a second connection while the first is in flight.
fn accept_one(port: u16, request: &Segment, accept: &StreamWriter<TcpStream>) {
    let key = (port, request.source, request.source_port);
    let (segment_reader, segment_writer) = new_stream(INBOUND_QUEUE_SIZE, 2);
    let (out_reader, out_writer) = new_stream(SEND_QUEUE_SIZE, 2);
    let (received_reader, received_writer) = new_stream(RECEIVE_QUEUE_SIZE, 2);
    let (hangup_reader, hangup_writer) = new_stream::<()>(HANGUP_QUEUE_SIZE, 2);
    match TCP_CONNECTIONS.sync_lock().entry(key) {
        Entry::Vacant(slot) => slot.insert(segment_writer),
        Entry::Occupied(_) => return,
    };
    crate::executor::spawn(accept_task(
        Owner {
            local_port: port,
            remote: request.source,
            remote_port: request.source_port,
            key,
            segment_reader,
            out_reader,
            out_writer,
            received_reader: Some(received_reader),
            received_writer,
            alive: Arc::new(AtomicBool::new(true)),
            hangup_reader,
            hangup_writer: Some(hangup_writer),
        },
        // The synchronize was consumed by the listener, so its sequence number has to come from
        // the request rather than being read from the new connection's own queue.
        request.sequence,
        accept.clone(),
    ))
    .ok();
}

/// Everything a connection task owns that does not change while it runs: the addresses, the queues,
/// and the alive flag. The changing numbers live in [Flow].
struct Owner {
    /// The local port.
    local_port: u16,
    /// The remote address.
    remote: IpAddr,
    /// The remote port.
    remote_port: u16,
    /// The tuple registered for this connection.
    key: ConnKey,
    /// The incoming segment queue.
    segment_reader: StreamReader<Segment>,
    /// The application's written byte queue read end.
    out_reader: StreamReader<u8>,
    /// The application's written byte queue write end, handed to the [TcpStream].
    out_writer: StreamWriter<u8>,
    /// The received byte queue read end, handed to the [TcpStream] once taken.
    received_reader: Option<StreamReader<Received>>,
    /// The received byte queue write end.
    received_writer: StreamWriter<Received>,
    /// Shared with the [TcpStream] so either side ending it closes the connection.
    alive: Arc<AtomicBool>,
    /// The queue the [TcpStream] writes to when it is dropped, which is the only way a parked task
    /// learns the application has gone.
    hangup_reader: StreamReader<()>,
    /// The write end of [Self::hangup_reader], cloned into the stream this task hands to the
    /// acceptor. [None] for an active open, whose stream [connect] built before the task started.
    hangup_writer: Option<StreamWriter<()>>,
}

/// The numbers an established transfer moves, with the connection that owns them.
struct Flow {
    /// The queues, addresses, and flag the connection owns.
    owner: Owner,
    /// The link layer segments are transmitted over.
    ethernet: EthernetLayer,
    /// The address of this station.
    local: IpAddr,
    /// The first sequence number not yet acknowledged from the peer.
    rcv_nxt: u32,
    /// The oldest number we sent that the peer has not acknowledged.
    snd_una: u32,
    /// The next number to transmit.
    snd_next: u32,
    /// The receive window the peer last advertised.
    peer_window: u16,
    /// Application bytes written but not acknowledged, oldest first.
    send_buf: VecDeque<u8>,
    /// The outstanding segment, by sequence number and a copy of its payload.
    in_flight: Option<(u32, Box<[u8]>)>,
    /// The peer has finished sending.
    peer_done: bool,
    /// We have sent a finish.
    fin_sent: bool,
    /// The connection is over, by reset or close.
    finished: bool,
}

impl Flow {
    /// Move every byte the application has written into the send buffer, without waiting.
    fn absorb(&mut self) {
        while let Some(byte) = self.owner.out_reader.get_next() {
            self.send_buf.push_back(byte);
        }
    }

    /// Transmit the next chunk of the send buffer if the window allows, returning whether it went.
    ///
    /// Stop and wait means at most one segment is outstanding at a time.
    async fn send_one(&mut self) -> bool {
        if self.in_flight.is_some() || self.send_buf.is_empty() || self.fin_sent {
            return false;
        }
        if (self.snd_next.wrapping_sub(self.snd_una) as u16) >= self.peer_window {
            return false;
        }
        let take = core::cmp::min(MSS, self.send_buf.len());
        let payload: Box<[u8]> = self.send_buf.iter().copied().take(take).collect();
        let sequence = self.snd_next;
        self.transmit(PSH | ACK, sequence, false, &payload).await;
        self.snd_next = self.snd_next.wrapping_add(payload.len() as u32);
        self.in_flight = Some((sequence, payload));
        true
    }

    /// Build and transmit one segment with this connection's addresses and current receive number.
    async fn transmit(&self, flags: u8, sequence: u32, mss: bool, payload: &[u8]) {
        let mut packet = RawEthernetPacket::new_box();
        let mut header = [0u8; 24];
        let header_len = build_header(
            &mut header,
            self.owner.local_port,
            self.owner.remote_port,
            sequence,
            self.rcv_nxt,
            flags,
            ADVERTISED_WINDOW,
            if mss { Some(MSS as u16) } else { None },
        );
        let remote = self.owner.remote;
        let local = self.local;
        let ipv4 = Ip4Layer::new(self.ethernet.clone(), remote, local);
        let total = header_len + payload.len();
        let _ = ipv4
            .send_raw_packet(
                |h| {
                    h.protocol = 6;
                    total as u16
                },
                |rp| {
                    let start = rp.length;
                    let _ = rp.push_data(&header[..header_len]);
                    let _ = rp.push_data(payload);
                    let checksum = super::tcp_checksum(rp, start, local, remote);
                    if let Some(slot) = rp.data.get_mut(start + 16..start + 18) {
                        slot.copy_from_slice(&checksum.to_be_bytes());
                    }
                },
                &mut packet,
            )
            .await;
    }

    /// Account for and answer one received segment, updating every number the handling changes.
    async fn handle(&mut self, seg: &Segment) {
        if seg.flags & RST != 0 {
            self.finished = true;
            self.peer_done = true;
            return;
        }
        self.peer_window = seg.window;

        if seg.flags & ACK != 0 {
            // Advance our send number only for something sent and not yet acknowledged.
            let distance = seg.ack.wrapping_sub(self.snd_una);
            if ack_advances(distance, self.snd_next.wrapping_sub(self.snd_una)) {
                self.snd_una = seg.ack;
                for _ in 0..(distance as usize).min(self.send_buf.len()) {
                    self.send_buf.pop_front();
                }
                if let Some((seq, payload)) = &self.in_flight {
                    // The outstanding segment is clear once its last byte is acknowledged.
                    if in_flight_acked(seg.ack, *seq, payload.len() as u32) {
                        self.in_flight = None;
                    }
                }
            }
        }

        // Deliver data that is exactly what comes next; out of order data is dropped and the
        // current number re-acknowledged, asking the peer to resend.
        let mut need_ack = false;
        if !seg.payload.is_empty() {
            if seg.sequence == self.rcv_nxt {
                let mut delivered = 0usize;
                for &byte in seg.payload.iter() {
                    if self
                        .owner
                        .received_writer
                        .try_write(Received::Data(byte))
                        .is_err()
                    {
                        break;
                    }
                    delivered += 1;
                }
                self.rcv_nxt = self.rcv_nxt.wrapping_add(delivered as u32);
                need_ack = true;
            } else {
                need_ack = true;
            }
        }
        if seg.flags & FIN != 0 && seg.sequence == self.rcv_nxt {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.peer_done = true;
            let _ = self.owner.received_writer.try_write(Received::End);
            need_ack = true;
        }

        // Acknowledge data, a finish, and any segment not fully delivered; a pure ack of our own
        // data needs no reply.
        if need_ack {
            self.transmit(ACK, self.snd_next, false, &[]).await;
        }
    }

    /// Whether the connection should no longer be serviced.
    fn done(&self) -> bool {
        self.finished
    }
}

/// Write the fixed and optional bytes of a tcp header, returning how many bytes it occupies.
///
/// The checksum field is left zero, because [super::tcp_checksum] fills it in once the payload has
/// been appended. `mss` is given on a synchronize or a synchronize acknowledgement, which carry the
/// option and so take twenty four bytes rather than twenty.
// One argument per field of the header, so the caller reads like the layout in RFC 793; packing them
// into a struct would only move the same eight names somewhere less convenient.
#[allow(clippy::too_many_arguments)]
fn build_header(
    buffer: &mut [u8; 24],
    local_port: u16,
    remote_port: u16,
    sequence: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
) -> usize {
    let header_len = if mss.is_some() { 24 } else { 20 };
    buffer[0..2].copy_from_slice(&local_port.to_be_bytes());
    buffer[2..4].copy_from_slice(&remote_port.to_be_bytes());
    buffer[4..8].copy_from_slice(&sequence.to_be_bytes());
    buffer[8..12].copy_from_slice(&ack.to_be_bytes());
    buffer[12] = ((header_len / 4) as u8) << 4;
    buffer[13] = flags;
    buffer[14..16].copy_from_slice(&window.to_be_bytes());
    // The checksum and urgent pointer are cleared so a reused buffer cannot carry an old value into
    // the checksum computation.
    buffer[16..20].copy_from_slice(&[0, 0, 0, 0]);
    if let Some(m) = mss {
        buffer[20] = 2;
        buffer[21] = 4;
        buffer[22..24].copy_from_slice(&m.to_be_bytes());
    }
    header_len
}

/// Whether an acknowledgement for `distance` bytes should advance our send number, given that
/// `outstanding` bytes have been sent and not yet acknowledged.
///
/// It must acknowledge something we have sent and not already accounted for: zero distance repeats a
/// number we have, and more than was sent acknowledges bytes that do not exist.
fn ack_advances(distance: u32, outstanding: u32) -> bool {
    distance != 0 && distance <= outstanding
}

/// Whether `ack` acknowledges every byte of the outstanding segment sent at `sequence` with
/// `payload_len` bytes of data.
fn in_flight_acked(ack: u32, sequence: u32, payload_len: u32) -> bool {
    ack.wrapping_sub(sequence) >= payload_len
}

/// Carry one accepted connection from its synchronize acknowledgement to the close.
async fn accept_task(owner: Owner, syn: u32, accept: StreamWriter<TcpStream>) {
    let ethernet = match default_ethernet().await {
        Some(e) => e,
        None => {
            TCP_CONNECTIONS.sync_lock().remove(&owner.key);
            return;
        }
    };
    let iss = next_isn();
    // The peer's initial number is the synchronize that started this connection, so the first
    // number we acknowledge is one past it. Our own starts at our initial number, which counts as
    // one sequence number sent.
    let mut flow = Flow {
        owner,
        ethernet,
        local: IpAddr::from(MY_IPV4_OCTETS),
        rcv_nxt: syn.wrapping_add(1),
        snd_una: iss,
        snd_next: iss.wrapping_add(1),
        peer_window: 1,
        send_buf: VecDeque::new(),
        in_flight: None,
        peer_done: false,
        fin_sent: false,
        finished: false,
    };

    // Acknowledge the synchronize. It counts as one number, so the acknowledgement answers the
    // synchronize plus one and our next number begins past our initial one.
    flow.transmit(SYN | ACK, iss, true, &[]).await;

    // Wait for the peer to acknowledge our synchronize. A retransmit of it earns another answer.
    while flow.snd_una == iss {
        if !flow.owner.alive.load(Ordering::SeqCst) {
            finish(&mut flow);
            return;
        }
        let seg = match flow.owner.segment_reader.next().await {
            Some(seg) => seg,
            None => {
                finish(&mut flow);
                return;
            }
        };
        if seg.flags & RST != 0 {
            finish(&mut flow);
            return;
        }
        if seg.flags & SYN != 0 {
            flow.rcv_nxt = seg.sequence.wrapping_add(1);
        }
        flow.peer_window = seg.window;
        // A real peer may coalesce the acknowledgement that completes the handshake with the
        // first bytes it sends. Feeding such a segment through [Flow::handle] rather than only
        // reading its acknowledgement here is what stops those bytes from being dropped: `handle`
        // both advances `snd_una` (which ends this wait) and delivers any payload. A bare
        // synchronize, which has nothing to deliver, only earns another answer.
        if (seg.flags & ACK != 0 && seg.ack.wrapping_sub(iss) >= 1) || !seg.payload.is_empty() {
            flow.handle(&seg).await;
        } else if seg.flags & SYN != 0 {
            flow.transmit(SYN | ACK, iss, true, &[]).await;
        }
    }

    // Hand the established connection to the acceptor, then move bytes.
    if let (Some(received_reader), Some(hangup_writer)) = (
        flow.owner.received_reader.take(),
        flow.owner.hangup_writer.clone(),
    ) {
        let stream = TcpStream {
            out: flow.owner.out_writer.clone(),
            received: received_reader,
            alive: flow.owner.alive.clone(),
            hangup: hangup_writer,
        };
        // An established connection with no waiting acceptor cannot be surfaced, so the queue
        // refuses it; the peer will close a connection nothing ever reads.
        let _ = accept.try_write(stream);
    }
    established(&mut flow).await;
    finish(&mut flow);
}

/// Move bytes in both directions for an established connection until it closes or resets.
async fn established(flow: &mut Flow) {
    let mut retries = 0;
    loop {
        flow.absorb();
        if flow.done() {
            return;
        }

        // While a segment is outstanding the peer must answer it before anything else is sent. This
        // is the only time the connection is not parked, so the retransmit clock is counted here.
        if let Some((seq, payload)) = flow.in_flight.clone() {
            let mut spins = 0;
            let mut deadline = deadline_after_ms(RTO_MS);
            loop {
                if let Some(seg) = flow.owner.segment_reader.get_next() {
                    flow.handle(&seg).await;
                    if flow.in_flight.is_none() || flow.finished {
                        break;
                    }
                }
                flow.absorb();
                if flow.done() {
                    return;
                }
                if !flow.owner.alive.load(Ordering::SeqCst) && flow.in_flight.is_none() {
                    return;
                }
                spins += 1;
                if reached(deadline, spins) {
                    spins = 0;
                    deadline = deadline_after_ms(RTO_MS);
                    retries += 1;
                    if retries > MAX_RETRIES {
                        flow.finished = true;
                        return;
                    }
                    flow.transmit(PSH | ACK, seq, false, &payload).await;
                }
                crate::executor::AsyncTask::yield_now().await;
            }
            retries = 0;
            continue;
        }

        // Nothing outstanding: try to send the next segment.
        if flow.send_one().await {
            continue;
        }

        // The application is gone with nothing left to send, so finish the connection.
        if !flow.owner.alive.load(Ordering::SeqCst) {
            if !flow.fin_sent && !flow.peer_done {
                flow.transmit(FIN | ACK, flow.snd_next, false, &[]).await;
                flow.fin_sent = true;
                flow.snd_next = flow.snd_next.wrapping_add(1);
            }
            return;
        }

        // The peer finished and all our data is acknowledged, so finish back and stop.
        if flow.peer_done && flow.send_buf.is_empty() && flow.in_flight.is_none() {
            if !flow.fin_sent {
                flow.transmit(FIN | ACK, flow.snd_next, false, &[]).await;
            }
            return;
        }

        // Idle: park until a segment arrives, the application writes, or the application goes away.
        // Parking is the point of the task model, so a quiet open connection costs nothing.
        match wait_for_activity(
            &mut flow.owner.segment_reader,
            &mut flow.owner.out_reader,
            &mut flow.owner.hangup_reader,
        )
        .await
        {
            Activity::Segment(Some(seg)) => flow.handle(&seg).await,
            Activity::Segment(None) => return,
            Activity::Hangup => {
                // Marking the connection dead and looping is how the check above the park closes it:
                // the peer gets the finish that tells it the session is over, and everything this
                // task owns is released with it.
                flow.owner.alive.store(false, Ordering::SeqCst);
            }
            Activity::Byte(byte) => {
                // The waiter already took this byte off the application's queue to discover that
                // the queue had anything on it, so put it back before draining the rest.
                flow.send_buf.push_back(byte);
                flow.absorb();
            }
        }
    }
}

/// Remove a connection from the tables and wake its reader with the end of data.
fn finish(flow: &mut Flow) {
    flow.finished = true;
    let _ = flow.owner.received_writer.try_write(Received::End);
    TCP_CONNECTIONS.sync_lock().remove(&flow.owner.key);
    flow.owner.alive.store(false, Ordering::SeqCst);
}

/// What woke a connection waiting while idle.
enum Activity {
    /// A segment arrived, or the inbound queue ended.
    Segment(Option<Segment>),
    /// The application wrote at least one byte; this is the first of them.
    Byte(u8),
    /// The application gave the connection up, so nothing will ever be written to it again.
    ///
    /// The written-byte queue cannot say this by itself: a stream reports having nothing to give
    /// right now, never that its writer has been dropped, so a task parked in the idle wait stayed
    /// parked after the application dropped its [TcpStream]. Nothing was coming to wake it, which
    /// meant the peer was never sent the finish that ends a session and the queues the connection
    /// owns were never freed.
    Hangup,
}

/// Park a connection until a segment arrives, the application writes, or the application hangs up.
///
/// Polling all three with one context lets a quiet connection sleep, because a write to any of them
/// wakes the task parked here. Hand written rather than built from a `select` macro so it does not
/// depend on the parts of `futures` not enabled for the kernel.
async fn wait_for_activity(
    segments: &mut StreamReader<Segment>,
    bytes: &mut StreamReader<u8>,
    hangup: &mut StreamReader<()>,
) -> Activity {
    Waiter {
        segments,
        bytes,
        hangup,
    }
    .await
}

/// The future behind [wait_for_activity].
struct Waiter<'a> {
    /// The incoming segment queue.
    segments: &'a mut StreamReader<Segment>,
    /// The application's written byte queue.
    bytes: &'a mut StreamReader<u8>,
    /// The queue a dropped [TcpStream] puts one element in.
    hangup: &'a mut StreamReader<()>,
}

impl core::future::Future for Waiter<'_> {
    type Output = Activity;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Activity> {
        let this = self.get_mut();
        if let Poll::Ready(seg) = Pin::new(&mut this.segments).poll_next(cx) {
            return Poll::Ready(Activity::Segment(seg));
        }
        if let Poll::Ready(Some(byte)) = Pin::new(&mut this.bytes).poll_next(cx) {
            return Poll::Ready(Activity::Byte(byte));
        }
        if Pin::new(&mut this.hangup).poll_next(cx).is_ready() {
            return Poll::Ready(Activity::Hangup);
        }
        Poll::Pending
    }
}

/// Test that the idle waiter hands over the byte it had to consume to notice any activity.
///
/// Discovering that the application wrote something means taking an element off the very queue the
/// connection task drains afterwards, so a byte that is noticed but not returned is a byte the peer
/// never receives. That is the single byte which used to disappear from the start of every echo.
#[doors_macros::doors_test]
fn tcp_waiter_keeps_byte_test() -> Result<(), ()> {
    use core::future::Future;

    /// One incoming segment, with nothing in it but the numbers that identify it.
    fn segment() -> Segment {
        Segment {
            source: IpAddr::from(MY_IPV4_OCTETS),
            source_port: 7,
            destination_port: 1235,
            sequence: 1,
            ack: 1,
            flags: ACK,
            window: 4096,
            payload: Box::new([]),
        }
    }

    let (mut segments, segment_in) = new_stream::<Segment>(4, 2);
    let (mut bytes, byte_in) = new_stream::<u8>(4, 2);
    let (mut hangup, hangup_in) = new_stream::<()>(1, 2);
    let waker = core::task::Waker::noop();
    let mut cx = Context::from_waker(waker);

    // A waiter is built for one attempt to wake, so each expansion borrows the queues only for as
    // long as that attempt takes and gives them back before they are read directly below.
    macro_rules! poll {
        () => {
            Pin::new(&mut Waiter {
                segments: &mut segments,
                bytes: &mut bytes,
                hangup: &mut hangup,
            })
            .poll(&mut cx)
        };
    }

    // Nothing queued on either side, so an open and quiet connection stays parked.
    if !matches!(poll!(), Poll::Pending) {
        return Err(());
    }

    // The first byte the application writes has to come back out of the wait, not just its
    // existence.
    byte_in.try_write(b'A').map_err(|_| ())?;
    if !matches!(poll!(), Poll::Ready(Activity::Byte(b'A'))) {
        return Err(());
    }
    // The waiter took that element off the queue rather than peeking at it, which is why the
    // connection task has to put it into the send buffer before draining what follows.
    if bytes.get_next().is_some() {
        return Err(());
    }
    // Everything written after it is still queued normally.
    byte_in.try_write(b'B').map_err(|_| ())?;
    byte_in.try_write(b'C').map_err(|_| ())?;
    if bytes.get_next() != Some(b'B') || bytes.get_next() != Some(b'C') {
        return Err(());
    }

    // An arriving segment is reported as a segment, and its payload is carried with it.
    segment_in.try_write(segment()).map_err(|_| ())?;
    if !matches!(poll!(), Poll::Ready(Activity::Segment(Some(_)))) {
        return Err(());
    }

    // With both queues ready at once the loser must keep its element, so nothing is lost whichever
    // one the waiter answers first.
    byte_in.try_write(b'D').map_err(|_| ())?;
    segment_in.try_write(segment()).map_err(|_| ())?;
    match poll!() {
        Poll::Ready(Activity::Segment(Some(_))) => {
            if bytes.get_next() != Some(b'D') {
                return Err(());
            }
        }
        Poll::Ready(Activity::Byte(b'D')) => {
            if segments.get_next().is_none() {
                return Err(());
            }
        }
        _ => return Err(()),
    }

    // A dropped stream has to wake a task that is parked with nothing else coming, which is the
    // whole reason the hang-up queue exists.
    hangup_in.try_write(()).map_err(|_| ())?;
    if !matches!(poll!(), Poll::Ready(Activity::Hangup)) {
        return Err(());
    }
    Ok(())
}

/// Test the acknowledgement arithmetic that drives the send side.
#[doors_macros::doors_test]
fn tcp_ack_advance_test() -> Result<(), ()> {
    // An acknowledgement advances only for bytes sent and not yet acknowledged.
    let iss: u32 = 1000;
    let snd_una = iss;
    let snd_next = iss + 500;
    let outstanding = snd_next.wrapping_sub(snd_una);
    // A new acknowledgement within what was sent advances, including the whole send range.
    assert!(ack_advances((iss + 100).wrapping_sub(snd_una), outstanding));
    assert!(ack_advances(outstanding, outstanding));
    // One already covered (zero distance) does not.
    assert!(!ack_advances(0, outstanding));
    // One past what was sent does not.
    assert!(!ack_advances(
        (iss + 600).wrapping_sub(snd_una),
        outstanding
    ));
    // A segment is cleared once its last byte is acknowledged, and not before.
    assert!(in_flight_acked(iss + 200, iss + 100, 100));
    assert!(!in_flight_acked(iss + 199, iss + 100, 100));
    Ok(())
}

/// Test the on the wire layout of a tcp header.
#[doors_macros::doors_test]
fn tcp_header_layout_test() -> Result<(), ()> {
    let mut buffer = [0u8; 24];
    // Without options: twenty bytes, each field at its fixed offset, checksum left zero.
    let len = build_header(
        &mut buffer,
        1234,
        80,
        0x1122_3344,
        0x5566_7788,
        ACK,
        4096,
        None,
    );
    assert_eq!(len, 20);
    assert_eq!(u16::from_be_bytes([buffer[0], buffer[1]]), 1234);
    assert_eq!(u16::from_be_bytes([buffer[2], buffer[3]]), 80);
    assert_eq!(
        u32::from_be_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]),
        0x1122_3344
    );
    assert_eq!(
        u32::from_be_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]),
        0x5566_7788
    );
    assert_eq!(buffer[12] >> 4, 5);
    assert_eq!(buffer[13], ACK);
    assert_eq!(u16::from_be_bytes([buffer[14], buffer[15]]), 4096);
    assert_eq!(u16::from_be_bytes([buffer[16], buffer[17]]), 0);
    // With the mss option: twenty four bytes and the option encoded as kind 2, length 4, value.
    let len = build_header(&mut buffer, 1, 2, 3, 4, SYN | ACK, 5, Some(1460));
    assert_eq!(len, 24);
    assert_eq!(buffer[12] >> 4, 6);
    assert_eq!(buffer[20], 2);
    assert_eq!(buffer[21], 4);
    assert_eq!(u16::from_be_bytes([buffer[22], buffer[23]]), 1460);
    Ok(())
}

/// Test parsing a tcp segment, including the bounds the parser has to refuse.
#[doors_macros::doors_test]
fn tcp_segment_parse_test() -> Result<(), ()> {
    let mut bytes = [0u8; 24];
    let len = build_header(&mut bytes, 1000, 2000, 7, 9, ACK | PSH, 64000, None);
    assert_eq!(len, 20);
    bytes[20] = 0xaa;
    bytes[21] = 0xbb;
    let seg = TcpPacket::try_from(&bytes[..22]).map_err(|_| ())?;
    assert_eq!(seg.source, 1000);
    assert_eq!(seg.destination, 2000);
    assert_eq!(seg.sequence, 7);
    assert_eq!(seg.ack, 9);
    assert_eq!(seg.flags, ACK | PSH);
    assert_eq!(seg.window, 64000);
    assert_eq!(seg.data_offset, 5);
    // The head covers exactly the header and the data is the rest.
    assert_eq!(seg.head.len(), 20);
    assert_eq!(seg.data, &[0xaa, 0xbb]);
    // A header claiming fewer than five words cannot be sliced, and is refused.
    let mut small = bytes;
    small[12] = 4 << 4;
    assert!(TcpPacket::try_from(&small[..22]).is_err());
    // A header whose declared length runs past the bytes that arrived is refused.
    assert!(TcpPacket::try_from(&bytes[..20 - 1]).is_err());
    // A buffer shorter than the fixed header is refused.
    assert!(TcpPacket::try_from(&bytes[..10]).is_err());
    Ok(())
}

/// Test that a segment built for transmission verifies on receipt, and does not once corrupted.
///
/// The send and receive checksum paths live in [super] and share only the algorithm, so this checks
/// they agree on the same bytes rather than each being right in isolation.
#[doors_macros::doors_test]
fn tcp_checksum_round_trip_test() -> Result<(), ()> {
    let local: IpAddr = [11, 11, 11, 12].into();
    let remote: IpAddr = [11, 11, 11, 11].into();
    let payload = [1u8, 2, 3, 4, 5];
    let mut packet = RawEthernetPacket::new_box();
    let mut header = [0u8; 24];
    let header_len = build_header(&mut header, 1234, 80, 100, 200, ACK | PSH, 65535, None);
    // The checksum field is zero when computed, which is what the verification then relies on.
    let start = packet.length;
    packet.push_data(&header[..header_len]).map_err(|_| ())?;
    packet.push_data(&payload).map_err(|_| ())?;
    let checksum = super::tcp_checksum(&packet, start, local, remote);
    packet.data[start + 16..start + 18].copy_from_slice(&checksum.to_be_bytes());

    // The bytes as they would arrive, parsed and checked against a matching ipv4 header. The
    // addresses there are in host order, the same octets the checksum covered.
    let arrived = packet.data[start..packet.length].to_vec();
    let seg = TcpPacket::try_from(&arrived[..]).map_err(|_| ())?;
    let ip = super::Ipv4PacketHeader {
        source: u32::from_be_bytes([11, 11, 11, 12]),
        destination: u32::from_be_bytes([11, 11, 11, 11]),
        ..Default::default()
    };
    assert!(super::tcp_checksum_valid(&ip, &seg));

    // Corrupting one payload byte leaves the checksum no longer verifying.
    let mut broken = arrived.clone();
    broken[header_len] ^= 0xff;
    let seg = TcpPacket::try_from(&broken[..]).map_err(|_| ())?;
    assert!(!super::tcp_checksum_valid(&ip, &seg));
    Ok(())
}
