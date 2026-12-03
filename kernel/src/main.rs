//! This is the kernel for the doors operating system. It is written in rust and pieces of it (as required) are written in assembly.

#![no_std]
#![no_main]
#![allow(async_fn_in_trait)]
#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![feature(allocator_api)]
#![feature(abi_x86_interrupt)]
#![feature(async_fn_traits)]
#![feature(auto_traits)]
#![feature(negative_impls)]
#![feature(proc_macro_hygiene)]
#![feature(stmt_expr_attributes)]
#![feature(type_alias_impl_trait)]

doors_macros::load_config!();

doors_macros::todo_item!("Don't use LockedArc in enum_dispatch");

extern crate alloc;

/// The string that identifies the kernel in memory
#[used]
#[no_mangle]
pub static KERNEL_STRING: &str = "DoorsOsIdentifier";

/// A test banner
#[used]
#[no_mangle]
pub static doors_banner: &str =
    const_format::concatcp!("doors version ", env!("CARGO_PKG_VERSION"));

/// A test program
const TEST_PRG: &[u8] = &[]; //include_bytes!("../../user/target/x86_64-unknown-doors/release/test2");

doors_macros::use_doors_test!();

mod common;

use core::net::IpAddr;
use core::str::FromStr;

pub use common::*;

pub mod boot;
#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
pub use boot::mem2::*;
#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
pub mod gdbstub;
pub mod kernel;
pub mod modules;
pub mod scheduler;

pub use boot::IoPortArray;
pub use boot::IoPortManager;
pub use boot::IoPortRef;

cfg_if::cfg_if! {
    if #[cfg(target_arch = "arm")] {
        /// The io port manager
        pub static IO_PORT_MANAGER: Option<&Locked<IoPortManager>> = None;
    } else if #[cfg(any(target_arch = "x86_64", target_arch = "x86"))] {
        /// The io port manager
        pub static IO_PORT_MANAGER: Option<&Locked<IoPortManager>> = Some(&boot::IOPORTS);
    }
}

/// Enhanced panic handler with DWARF-based unwinding support
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // Disable interrupts to prevent interference during panic handling
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    unsafe {
        core::arch::asm!("cli");
    }

    // Print panic location and message
    if let Some(location) = info.location() {
        crate::VGA.print_fixed_str(doors_macros2::fixed_string_format!(
            "Panic at {}:{}\r\n",
            location.file(),
            location.line()
        ));
    }

    // Print the panic message
    if let Some(msg) = info.message().as_str() {
        crate::VGA.print_str("Message: ");
        crate::VGA.print_str(msg);
        crate::VGA.print_str("\r\n");
    }

    // Halt the system
    loop {
        #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
        unsafe {
            core::arch::asm!("hlt");
        }
        #[cfg(target_arch = "arm")]
        unsafe {
            core::arch::asm!("wfi", options(nomem, preserves_flags));
        }
    }
}

use futures::StreamExt;
use kernel::SystemTrait;
use modules::rng;
use modules::rng::RngTrait;
pub use modules::video::TextDisplay;

/// This is an example of a future that is non-Send.
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
async fn non_send_future() {
    let mut nonsend = NonSendable::default();
    crate::VGA.print_str_async("Stuff 1\r\n").await;
    nonsend.do_thing();
    crate::VGA.print_str_async("Stuff 2\r\n").await;
    nonsend.do_thing();
    crate::VGA.print_str_async("Stuff 3\r\n").await;
    nonsend.do_thing();
    crate::VGA.print_str_async("Stuff 4\r\n").await;
    nonsend.do_thing();
}

/// This creates the multiboot2 signature that allows the kernel to be booted by a multiboot compliant bootloader such as grub.
#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
#[link_section = ".multiboot"]
#[used]
static MULTIBOOT_HEADER: boot::multiboot::Multiboot = boot::multiboot::Multiboot::new();

/// Used to debug some stuff in the kernel
pub static DEBUG_STUFF: Locked<[u32; 82]> = Locked::new([0; 82]);

#[cfg_attr(feature = "backtrace", doors_macros::framed)]
async fn user_binary_test() {
    let b = object::read::File::parse(TEST_PRG);
    if let Ok(bin) = b {
        //crate::SYSTEM.read().create_process(&bin);
    }
}

#[doors_macros::config_check_equals_attr(network, "true")]
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
async fn tftp_test() {
    let udp = {
        loop {
            let udp = modules::network::get_udp(IpAddr::from_str("11.11.11.11").unwrap(), 69).await;
            if let Some(udp) = udp {
                crate::VGA.print_str("GOT A UDP OBJECT\r\n");
                break udp;
            }
            executor::AsyncTask::yield_now().await;
        }
    };
    udp.send_data(&[1, 2, 3, 4]).await;
    crate::VGA.print_str("DONE WITH UDP TEST\r\n");
    // Receiving is the other half of what this test exists to check, and it is the half that
    // needs the layer kept open: dropping it unbinds the source port, so a peer sending back
    // afterwards would find no listener. Every datagram the peer sends to the port this layer
    // bound is reported as it arrives.
    let mut received = 0;
    let mut stream = udp.read_stream();
    while let Some(packet) = stream.next().await {
        received += 1;
        crate::VGA.print_str(&alloc::format!(
            "UDP RECEIVED {} datagram(s): {} bytes from {}:{}: {:02x?}\r\n",
            received,
            packet.data().len(),
            packet.source_port(),
            packet.destination_port(),
            packet.data()
        ));
    }
}

/// Report one check of the udp send test.
///
/// Every line starts with the same tag so that the result of the test can be read out of a serial
/// log with a single search.
fn udp_send_report(status: &str, name: &str, detail: impl core::fmt::Display) {
    udp_test_report("UDP SEND TEST", status, name, detail);
}

/// Report one check of the udp receive test.
fn udp_receive_report(status: &str, name: &str, detail: impl core::fmt::Display) {
    udp_test_report("UDP RECEIVE TEST", status, name, detail);
}

/// Print one check of a udp test.
///
/// The statuses mean what they mean in the `network_test` tool: `WARN` is a condition of the link
/// rather than of the kernel, and `FAIL` is the kernel's own.
fn udp_test_report(tag: &str, status: &str, name: &str, detail: impl core::fmt::Display) {
    crate::VGA.print_str(&alloc::format!("{tag} {status:<4} {name}: {detail}\r\n"));
}

/// A task that exercises the udp send interface of [modules::network].
///
/// The two checks that need no peer on the link come first and are the point of the task: they are
/// only possible because sending now reports [modules::network::UdpSendError] instead of dropping a
/// datagram quietly. The datagrams that do go out carry four bytes to port 69 of the peer address,
/// which is what `tftp_test` sends and therefore what the `network_test` tool verifies frame by
/// frame; a different size or port would make that tool report the kernel's own traffic as wrong.
///
/// Without a peer to answer the arp requests, each datagram aimed at it pays the retries of the
/// address resolution code in `modules::network`, which is why only a handful are sent.
#[doors_macros::config_check_equals_attr(network, "true")]
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
async fn udp_send_test() {
    use modules::network::UdpSendError;

    crate::VGA
        .print_str_async("Starting udp send test\r\n")
        .await;
    // The same peer and port `tftp_test` uses, so that both tasks' frames satisfy the same checks.
    let peer = IpAddr::from_str("11.11.11.11").unwrap();
    /// The port of the peer that datagrams are sent to.
    const PEER_PORT: u16 = 69;
    /// A payload of the one size the `network_test` tool expects from the kernel.
    const PAYLOAD: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];
    /// How long to leave between the datagrams, so that the receive task can run.
    const SEND_DELAY_MS: u32 = 10_000;

    // A sender cannot be built before a driver has registered an adapter, and the two ways that can
    // fail are reported rather than assumed, so that a machine with no card at all says so.
    let mut attempts = 0;
    let sender = loop {
        match modules::network::UdpSender::new().await {
            Ok(sender) => break sender,
            Err(UdpSendError::NoAdapter) => {
                attempts += 1;
                if attempts == 100_000 {
                    crate::VGA.print_str("UDP SEND TEST SKIP no adapter was registered\r\n");
                    return;
                }
                executor::AsyncTask::yield_now().await;
            }
            Err(e) => {
                udp_send_report("FAIL", "building a sender", format_args!("{e}"));
                return;
            }
        }
    };
    udp_send_report(
        "PASS",
        "building a sender",
        format_args!("using source port {}", sender.source_port()),
    );

    // A datagram too long for one frame cannot be fragmented, so it has to be refused here.
    match sender
        .send_to(peer, PEER_PORT, &alloc::vec![0u8; 1500])
        .await
    {
        Err(UdpSendError::PayloadTooLong(len)) => udp_send_report(
            if len == 1500 { "PASS" } else { "FAIL" },
            "oversize payload refused",
            format_args!("reported {len} bytes"),
        ),
        other => udp_send_report(
            "FAIL",
            "oversize payload refused",
            format_args!("{other:?}"),
        ),
    }

    // Only ipv4 can be carried, and a v6 destination has to be reported rather than ignored.
    match sender
        .send_to(
            IpAddr::V6(core::net::Ipv6Addr::LOCALHOST),
            PEER_PORT,
            &PAYLOAD,
        )
        .await
    {
        Err(UdpSendError::NotIpv4) => udp_send_report(
            "PASS",
            "ipv6 destination refused",
            format_args!("nothing was transmitted"),
        ),
        other => udp_send_report(
            "FAIL",
            "ipv6 destination refused",
            format_args!("{other:?}"),
        ),
    }

    // The datagrams that have to reach the wire are spaced out rather than retried in a tight
    // loop: the answer a peer gives to an arp request is only recorded when the receive task is
    // given a turn, and a task that spins on yields starves it. Waiting on a timer between attempts
    // is what lets a later one resolve the address the first could not.
    let mut sent = 0;
    for i in 0..3 {
        // Only the last byte differs, so each datagram on the wire can be told apart.
        let mut data = PAYLOAD;
        data[3] = i;
        match sender.send_to(peer, PEER_PORT, &data).await {
            Ok(()) => {
                sent += 1;
                udp_send_report(
                    "PASS",
                    "UdpSender::send_to",
                    format_args!("datagram {i} queued"),
                );
            }
            // Nothing the kernel did wrong: the peer simply never answered for the address, which
            // is what a machine with nothing on the other end of the cable looks like.
            Err(UdpSendError::NoLinkAddress(ip)) => udp_send_report(
                "WARN",
                "UdpSender::send_to",
                format_args!("datagram {i} dropped, no link address for {ip}"),
            ),
            Err(e) => udp_send_report("FAIL", "UdpSender::send_to", format_args!("{e}")),
        }
        modules::timer::delay_ms_async(SEND_DELAY_MS).await;
    }

    // The one shot form of the interface, for a task that has exactly one datagram to produce and
    // no use for an endpoint of its own.
    match modules::network::send_udp(peer, PEER_PORT, &PAYLOAD).await {
        Ok(()) => {
            sent += 1;
            udp_send_report("PASS", "send_udp", format_args!("one datagram queued"));
        }
        Err(UdpSendError::NoLinkAddress(ip)) => {
            udp_send_report("WARN", "send_udp", format_args!("no link address for {ip}"))
        }
        Err(e) => udp_send_report("FAIL", "send_udp", format_args!("{e}")),
    }

    // A bound layer is the other way to send, and the one to use when the destination is reused or
    // when the answers matter: the source port it holds stays out of the reach of every other
    // sender until it is dropped.
    let bound = match modules::network::bind_udp(peer, PEER_PORT).await {
        Ok(layer) => layer,
        Err(e) => {
            udp_send_report("FAIL", "bind_udp", format_args!("{e}"));
            return;
        }
    };
    udp_send_report(
        "PASS",
        "bind_udp",
        format_args!("bound to source port {}", bound.source_port()),
    );
    match bound.send(&PAYLOAD).await {
        Ok(()) => {
            sent += 1;
            udp_send_report(
                "PASS",
                "UdpLayer::send",
                format_args!("one datagram queued"),
            );
        }
        Err(UdpSendError::NoLinkAddress(ip)) => udp_send_report(
            "WARN",
            "UdpLayer::send",
            format_args!("no link address for {ip}"),
        ),
        Err(e) => udp_send_report("FAIL", "UdpLayer::send", format_args!("{e}")),
    }
    udp_send_report(
        if sent > 0 { "PASS" } else { "WARN" },
        "finished",
        format_args!("{sent} of 5 datagrams reached the adapter"),
    );
    crate::VGA.print_str("DONE WITH UDP SEND TEST\r\n");
    // The layer is kept open for the rest of the boot, and with it the source port it bound.
    // `network_test` sends its own datagrams to the port the last frame it saw came from, so
    // releasing it here would hand the tool's probes to a port with no listener, and the receive
    // side of what this task put on the wire would never be seen. Every arrival is reported.
    let mut received = 0;
    let mut stream = bound.read_stream();
    while let Some(packet) = stream.next().await {
        received += 1;
        crate::VGA.print_str(&alloc::format!(
            "UDP SEND TEST RECEIVED {} datagram(s) on port {}: {} bytes from {}:{}: {:02x?}\r\n",
            received,
            bound.source_port(),
            packet.data().len(),
            packet.source_port(),
            packet.destination_port(),
            packet.data()
        ));
    }
}

/// A task that exercises the receive side of the udp interface of [modules::network].
///
/// What is checked without a peer is the bookkeeping a listener exists to do: that a port can be
/// bound with each of the three [modules::network::UdpPeer] filters, that listeners with different
/// filters may hold one port at the same time, and that taking the same binding twice is reported
/// rather than quietly splitting a peer's traffic between two readers that cannot see each other.
/// Which of the listeners sharing a port a datagram belongs to is settled by
/// `udp_peer_matching_test`, a kernel unit test that can try every combination.
///
/// The listener that accepts anything is then kept open, because that is the half only a peer on
/// the link can show: every datagram that reaches it is printed with the address and port it came
/// from, which is what a filter selects on and what a reply is sent to.
#[doors_macros::config_check_equals_attr(network, "true")]
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
async fn udp_receive_test() {
    use modules::network::{UdpBindError, UdpListener, UdpPeer};

    crate::VGA
        .print_str_async("Starting udp receive test\r\n")
        .await;
    let peer = IpAddr::from_str("11.11.11.11").unwrap();
    /// The port of this station all three listeners share.
    const LISTEN_PORT: u16 = 69;
    /// A peer's own port, as it appears in the datagrams it sends. A server answering a request
    /// speaks from the well known port it was asked about, which is what the narrow filters below
    /// select on.
    const PEER_PORT: u16 = 69;

    // A port cannot be bound before a driver has registered an adapter, and the wait for one is
    // bounded so that a machine with no card at all says so instead of spinning forever.
    let mut attempts = 0;
    let anything = loop {
        match UdpListener::bind(LISTEN_PORT, UdpPeer::Any).await {
            Ok(listener) => break listener,
            Err(UdpBindError::NoAdapter) => {
                attempts += 1;
                if attempts == 100_000 {
                    crate::VGA.print_str("UDP RECEIVE TEST SKIP no adapter was registered\r\n");
                    return;
                }
                executor::AsyncTask::yield_now().await;
            }
            Err(e) => {
                udp_receive_report("FAIL", "binding a port", format_args!("{e}"));
                return;
            }
        }
    };
    udp_receive_report(
        "PASS",
        "any sender",
        format_args!("listening on port {}", anything.port()),
    );

    // Two narrower listeners on the same port. Neither is in the way of the other, nor of the one
    // above, because a binding is the port and the filter together.
    let from_peer = match UdpListener::bind(LISTEN_PORT, UdpPeer::Endpoint(peer, PEER_PORT)).await {
        Ok(listener) => {
            udp_receive_report(
                "PASS",
                "one address and port",
                format_args!("also listening on port {LISTEN_PORT} for {peer}:{PEER_PORT}"),
            );
            listener
        }
        Err(e) => {
            udp_receive_report("FAIL", "one address and port", format_args!("{e}"));
            return;
        }
    };
    let from_port = match UdpListener::bind(LISTEN_PORT, UdpPeer::Port(PEER_PORT)).await {
        Ok(listener) => {
            udp_receive_report(
                "PASS",
                "any address and one port",
                format_args!(
                    "also listening on port {LISTEN_PORT} for anyone sending from {PEER_PORT}"
                ),
            );
            listener
        }
        Err(e) => {
            udp_receive_report("FAIL", "any address and one port", format_args!("{e}"));
            return;
        }
    };

    // The same port and filter twice has to be refused. Nothing is read from the two narrow
    // listeners, which is only safe because a listener whose queue is full sheds datagrams instead
    // of stopping reception for everybody else.
    match UdpListener::bind(LISTEN_PORT, UdpPeer::Any).await {
        Err(UdpBindError::PortInUse(port)) => udp_receive_report(
            "PASS",
            "duplicate binding refused",
            format_args!("port {port} with the same filter was already taken"),
        ),
        Err(e) => udp_receive_report("FAIL", "duplicate binding refused", format_args!("{e}")),
        Ok(_) => udp_receive_report(
            "FAIL",
            "duplicate binding refused",
            format_args!("the second listener took port {LISTEN_PORT} anyway"),
        ),
    }

    // What each listener holds, reported so that a log says which bindings were standing at the
    // time a datagram was or was not delivered.
    udp_receive_report(
        "PASS",
        "bindings",
        format_args!(
            "port {LISTEN_PORT} held by {}, {}, and {}",
            anything.peer(),
            from_port.peer(),
            from_peer.peer()
        ),
    );
    crate::VGA.print_str("DONE WITH UDP RECEIVE TEST\r\n");
    // The three listeners are kept alive by parking on the loosest of them. Dropping any one of
    // them would release its binding, and the sharing this task just checked would stop being
    // observable while the machine still has a peer that could exercise it.
    let mut received = 0;
    let mut stream = anything.read_stream();
    while let Some(packet) = stream.next().await {
        received += 1;
        crate::VGA.print_str(&alloc::format!(
            "UDP RECEIVE TEST RECEIVED {} datagram(s) on port {} from {}:{}: {} bytes: {:02x?}\r\n",
            received,
            anything.port(),
            packet.source_address(),
            packet.source_port(),
            packet.data().len(),
            packet.data()
        ));
    }
}

#[cfg_attr(feature = "backtrace", doors_macros::framed)]
async fn keyboard_test() {
    crate::VGA
        .print_str_async("Starting keyboard test\r\n")
        .await;
    crate::executor::spawn(async {
        crate::VGA.print_str_async("Running spawn test\r\n").await;
    });
    let p = crate::common::KEYBOARD.read();
    let k = match p.as_ref() {
        Some(k) => k,
        None => {
            // Machines without a keyboard simply skip this test
            return;
        }
    };
    let mut s = k.read_stream();
    while let Some(a) = s.next().await {
        crate::VGA
            .print_str_async(&alloc::format!("ASYNC RECEIVED A {:x}\r\n", a))
            .await;
        crate::executor::print_locations().await;
    }
}

/// A test function for the kernel
fn test_function() {
    for _ in 0..10 {
        crate::VGA.print_str("Test print from a separate thread\r\n");
        scheduler::yield_task();
    }
}

/// A task that prints asynchronously with a delay between each print, used to check that
/// async timer wakes work
async fn async_test_function() {
    for i in 0..10 {
        crate::VGA.print_str(&alloc::format!("Test async print {} with delay\r\n", i));
        modules::timer::delay_ms_async(1000).await;
    }
}

doors_macros::define_doors_test_runner!();

/// This function runs the kernel tests
fn kernel_testing_thread() {
    if DoorsTester::doors_test_main().is_err() {
        crate::VGA.print_str("At least one test failed\r\n");
    }
}

fn main() -> ! {
    {
        {
            let s = scheduler::Scheduler::new(TaskId::default());
            scheduler::SCHEDULER.write().replace(s);
        }
        {
            let sys = SYSTEM.read();
            sys.enable_interrupts();
            sys.init();
            scheduler::SCHEDULER
                .read()
                .as_ref()
                .unwrap()
                .spawn_thread(test_function);
            #[doors_macros::config_check_equals_attr(gdbstub, "true")]
            {
                scheduler::SCHEDULER
                    .read()
                    .as_ref()
                    .unwrap()
                    .spawn_thread(gdbstub::sync_run);
            }
            let main_stack = sys.main_stack();
            scheduler::SCHEDULER
                .read()
                .as_ref()
                .unwrap()
                .timer_setup(main_stack.0, main_stack.1);
            crate::DEBUG_PRINT.store(true, core::sync::atomic::Ordering::SeqCst);
        }
        if doors_macros::config_check_equals!(test, "true") {
            scheduler::SCHEDULER
                .read()
                .as_ref()
                .unwrap()
                .spawn_thread(kernel_testing_thread);
        }
        {
            let mut d = kernel::DISPLAYS.sync_lock();
            if d.exists(0) {
                let e = d.module(0);
                let mut f = e.sync_lock();
                if let Some(fb) = f.try_get_pixel_buffer() {
                    crate::VGA.print_str("Writing random data to framebuffer\r\n");
                    let mut rng = kernel::RNGS.sync_lock();
                    let rngm = rng.module(0);
                    let rng = rngm.sync_lock();
                    loop {
                        rng.generate_iter(fb.iter_bytes());
                    }
                }
            }
        }
        let mut executor = Executor::default();
        if doors_macros::config_check_equals!(test, "true") {
            executor.spawn_closure_local(non_send_future()).unwrap();
        }
        #[doors_macros::config_check_equals_attr(network, "true")]
        {
            executor.spawn(tftp_test()).unwrap();
            executor.spawn(udp_send_test()).unwrap();
            executor.spawn(udp_receive_test()).unwrap();
        }
        executor
            .spawn(async {
                crate::VGA
                    .print_str_async("1234567890123456789012345678901234567890DUMMY STUFF\r\n")
                    .await;
                crate::VGA.print_str("This is a test of sync printing\r\n");
                crate::VGA.print_str_async("Registering LFSR rng\r\n").await;
                let rng = rng::RngLfsr::new();
                kernel::RNGS
                    .lock()
                    .await
                    .register_rng(rng::Rng::Lfsr(LockedArc::new(rng)));
                for _ in 0..100 {
                    crate::VGA.print_str_async("DUMMY STUFF\r\n").await;
                    crate::VGA.print_str("This is a test of sync printing\r\n");
                    executor::AsyncTask::yield_now().await;
                }
            })
            .unwrap();
        #[doors_macros::module_builtin_attr(pci, "true")]
        executor
            .spawn(async {
                modules::pci::setup_pci().await;
                let sys = SYSTEM.read();
                sys.acpi_debug().await;
            })
            .unwrap();
        executor
            .spawn(async {
                for i in 0..32 {
                    crate::VGA
                        .print_str_async(&alloc::format!("I am groot {}\r\n", i))
                        .await;
                    executor::AsyncTask::yield_now().await;
                }
            })
            .unwrap();
        executor
            .spawn(async {
                for i in 0..32 {
                    crate::VGA
                        .print_str_async(&alloc::format!("I am batman {}\r\n", i))
                        .await;
                    crate::modules::timer::delay_ms_sync(1000);
                    executor::AsyncTask::yield_now().await;
                }
            })
            .unwrap();
        executor.spawn(keyboard_test()).unwrap();
        executor.spawn(user_binary_test()).unwrap();
        let _ = executor.spawn(async {
            scheduler::SCHEDULER
                .read()
                .as_ref()
                .unwrap()
                .task_terminator()
                .await;
        });
        let _ = executor.spawn(async_test_function());
        let ge = GlobalExecutor::new(executor);
        crate::kernel::EXECUTOR.write().replace(ge);
        crate::kernel::EXECUTOR.read().as_ref().unwrap().run()
    }
}

doors_macros::populate_todo_list!();
