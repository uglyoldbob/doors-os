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
