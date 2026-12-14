//! This module contains x86 32-bit specific code relating to how the machine boots up.

use crate::kernel;
use crate::modules::interrupt::InterruptControllerTrait;
use crate::LockedArc;
use alloc::alloc::Allocator;
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::ptr::NonNull;
use lazy_static::lazy_static;

use super::SharedHandler;

mod gdt;
use gdt::GlobalDescriptorTable;
mod idt;
use idt::InterruptDescriptorTable;
pub mod memory;

pub use memory::memory as mem2;

/// Defines the starting address for user space heap
pub const USER_SPACE_START: usize = 1 << 30;

use x86::segmentation::Descriptor;

/// Driver for the APIC on x86 hardware
pub struct X86Apic {}

impl X86Apic {
    /// Retrieve an instance of the hardware
    pub fn get() -> Self {
        Self {}
    }
}

/// The size of the main/boot kernel stack in bytes
pub const MAIN_STACK_SIZE: u32 = 8 * 1024;

/// This function is responsible for building a gdt that can be built at compile time.
const fn make_gdt_table() -> GlobalDescriptorTable {
    let mut gdtb = GlobalDescriptorTable::new();
    gdtb.const_add_entry(Descriptor {
        upper: 0b00000000110011111001101000000000,
        lower: 0xffff,
    });
    gdtb.const_add_entry(Descriptor {
        upper: 0b00000000110011111001001000000000,
        lower: 0xffff,
    });
    gdtb
}

/// A struct for creating a global descriptor table pointer, suitable for loading with lidtr
#[repr(C, packed)]
pub struct GdtPointer<'a> {
    /// The size of the gdt table in bytes minus 1. See x86 processor manual for more information.
    size: u16,
    /// The address of the global descriptor table.
    address: &'a GlobalDescriptorTable,
}

#[repr(align(8))]
/// Holder structure for a Global descriptor table pointer, aligning the start of the structure as required.
pub struct GdtPointerHolder<'a> {
    /// The gdt pointer
    _d: GdtPointer<'a>,
}

/// The global descriptor table
pub static GDT_TABLE: GlobalDescriptorTable = make_gdt_table();

/// lidtr is used with this data structure.
#[no_mangle]
pub static GDT_TABLE_PTR: GdtPointerHolder = GdtPointerHolder {
    _d: GdtPointer {
        size: GDT_TABLE.limit(),
        address: &GDT_TABLE,
    },
};

lazy_static! {
    static ref APIC: spin::Mutex<X86Apic> = spin::Mutex::new(X86Apic::get());
}

/// Entry for the debug exception when a gdbstub can be built.
///
/// A single step has to be able to stop the context it stepped, and the register set the debugger
/// inspects afterwards has to be the one the processor actually held, so everything the cpu did not
/// save is saved here.
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
#[unsafe(naked)]
extern "C" fn debug_exception() {
    core::arch::naked_asm!(
        "\
        pushal;\
        mov ebp, esp;\
        and esp, -16;\
        push ebp;\
        call {handler};\
        add esp, 4;\
        mov esp, ebp;\
        popal;\
        iretd",
        handler = sym debug_rust
    )
}

/// The debug exception, with the whole register set in reach.
///
/// The frame is handed over mutable and the epilogue restores from it, so anything the debugger
/// writes there is what the context resumes with.
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
extern "C" fn debug_rust(frame: &mut crate::gdbstub::trap::TrapFrame) {
    // SAFETY: this is the trap entry for the exception, and the frame is the one the epilogue above
    // restores from, which is exactly the arrangement [crate::gdbstub::trap::debug] requires.
    if unsafe { crate::gdbstub::trap::debug(frame) } {
        return;
    }
    let handle = super::EXCEPTION_HANDLERS[1].sync_lock();
    if let Some(h) = handle.as_ref() {
        h.call();
    } else {
        loop {
            unsafe { x86::halt() };
        }
    }
}

/// Entry for the breakpoint exception when a gdbstub can be built.
///
/// Almost every debugger stop arrives here, and it is the reason this cannot be an ordinary interrupt
/// handler: a context the debugger wants held stays inside [breakpoint_rust] until the debugger lets
/// it go, and leaves through the epilogue below with whatever registers the debugger put in the frame.
///
/// Before the stub existed this vector had no entry at all, so a breakpoint instruction took a general
/// protection fault instead and the machine halted.
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
#[unsafe(naked)]
extern "C" fn breakpoint_exception() {
    core::arch::naked_asm!(
        "\
        pushal;\
        mov ebp, esp;\
        and esp, -16;\
        push ebp;\
        call {handler};\
        add esp, 4;\
        mov esp, ebp;\
        popal;\
        iretd",
        handler = sym breakpoint_rust
    )
}

/// The breakpoint exception, with the whole register set in reach.
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
extern "C" fn breakpoint_rust(frame: &mut crate::gdbstub::trap::TrapFrame) {
    // SAFETY: the frame is the one the epilogue above restores, which is what lets the debugger both
    // read the stopped context and change where it goes next.
    if unsafe { crate::gdbstub::trap::breakpoint(frame) } {
        return;
    }
    let handle = super::EXCEPTION_HANDLERS[3].sync_lock();
    if let Some(h) = handle.as_ref() {
        h.call();
    } else {
        loop {
            unsafe { x86::halt() };
        }
    }
}

/// Point the two debugger trap entries at their handlers.
///
/// Only done when the stub is built, because with the stub off the entries used to be absent and
/// nothing in the kernel was expected to take either exception.
///
/// # Safety
///
/// The table must not be loaded yet, or an exception could arrive at a half written entry.
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
unsafe fn install_debug_entries(idt: &mut InterruptDescriptorTable) {
    idt.set_handler_addr(1, debug_exception as *const ());
    idt.set_handler_addr(3, breakpoint_exception as *const ());
}

/// The other half of [install_debug_entries], for a machine with no stub to point at.
///
/// # Safety
///
/// As for [install_debug_entries].
#[doors_macros::config_check_equals_attr(gdbstub, "false")]
unsafe fn install_debug_entries(_idt: &mut InterruptDescriptorTable) {}

/// The divide by zero handler
pub extern "x86-interrupt" fn divide_by_zero_exception(_: u32) {
    crate::VGA.stop_async();
    crate::VGA.print_str("Divide by zero\r\n");
    loop {
        unsafe { x86::halt() };
    }
}

///The handler for segment not present
pub extern "x86-interrupt" fn segment_not_present_exception(_: u32, _code: u32) {
    crate::VGA.stop_async();
    crate::VGA.print_str("Segment not present\r\n");
    loop {
        unsafe { x86::halt() };
    }
}

///Exception handler
pub extern "x86-interrupt" fn invalid_opcode_exception(_: u32) {
    crate::VGA.stop_async();
    crate::VGA.print_str("Invalid opcode exception\r\n");
    loop {
        unsafe { x86::halt() };
    }
}

///Exception handler
pub extern "x86-interrupt" fn double_fault_exception(_: u32, _code: u32) {
    crate::VGA.stop_async();
    crate::VGA.print_str("Double fault excpetion\r\n");
    loop {
        unsafe { x86::halt() };
    }
}
///Exception handler
pub extern "x86-interrupt" fn gpf_exception(c1: u32, code: u32) {
    crate::VGA.stop_async();
    crate::VGA.print_str("Gpf exception\r\n");
    crate::VGA.print_fixed_str(doors_macros2::fixed_string_format!(
        "{:x} {:x}\r\n",
        c1,
        code
    ));
    let table = (code >> 1) & 3;
    match table {
        0 => crate::VGA.print_str("GDT, "),
        2 => crate::VGA.print_str("LDT, "),
        _ => crate::VGA.print_str("IDT, "),
    }
    let index = (code >> 3) & 0x1FFF;
    crate::VGA.print_fixed_str(doors_macros2::fixed_string_format!("0x{:x}\r\n", index));
    crate::VGA.sync_flush();
    loop {
        unsafe { x86::halt() };
    }
}
///Exception handler
pub extern "x86-interrupt" fn page_fault_exception(_: u32, _code: u32) {
    crate::VGA.stop_async();
    crate::VGA.print_str("Page fault exception\r\n");
    loop {
        unsafe { x86::halt() };
    }
}

/// The ending portion of an irq handler
///
/// The acknowledgement runs with maskable interrupts switched off, restoring whatever the interrupt
/// flag was beforehand. Everything it takes is a spin lock - the controller behind a reader/writer
/// lock, and the interrupt controller's own registers behind a guard - and none of them is
/// reentrant, so an interrupt that arrives between taking one and releasing it spins forever on a
/// holder that cannot run until the new handler returns.
///
/// And this function really can be entered with interrupts on. A context switch saves nothing but
/// the stack pointer, so a task that a tick switched out in the middle of this handler - the tick's
/// acknowledgement is deferred until it is resumed, because the switch leaves the interrupt through
/// another context rather than through a return - carries on from where it stopped with the
/// interrupt flag of whatever yielded to it, and yielding happens in ordinary task context, where
/// interrupts are enabled. Without the mask a second interrupt that lands inside the resumed
/// acknowledgement wedges the machine for good: the cpu sits in the end of interrupt spin loop,
/// waiting on a lock held by the code it just interrupted, which nothing is ever coming to
/// release.
///
/// The flags are saved and restored as raw bits rather than through the `x86` crate's flag accessors
/// because those model the register as a set of known bits, and writing the truncated value back
/// would drop the ones it does not name.
pub fn finish_irq(irqnum: u8) {
    // SAFETY: pushfd/popfd only move the flags register through a general purpose register, this
    // sequence always restores the value it saved, and no memory outside the stack is touched.
    let flags: u32 = unsafe {
        let f: u32;
        core::arch::asm!("pushfd", "pop {f}", f = out(reg) f);
        f
    };
    // SAFETY: cli only clears the interrupt flag, which the restore below puts back.
    unsafe { x86::irq::disable() };
    {
        let p = crate::kernel::INTERRUPT_CONTROLLER.read();
        if let Some(p) = p.as_ref() {
            p.end_of_interrupt(irqnum)
        }
    }
    // SAFETY: this restores exactly the value saved above, so it cannot enable interrupts on a
    // machine that had them masked on entry.
    unsafe { core::arch::asm!("push {f}", "popfd", f = in(reg) flags) };
}

/// The irq handler for every legacy interrupt line.
///
/// The generic argument is the 8259 interrupt number, which is also the index of the handler in
/// [super::IRQ_HANDLERS]. Every line is covered, not only the ones the machines in `configs/` happen
/// to use today: an interrupt delivered on a vector that has no handler faults instead of being
/// serviced, which for a device such as the pro/1000 means the driver waits forever for an interrupt
/// that the cpu refused to take.
///
/// The lock is taken to reach the handler and then given up before the handler is called, exactly as
/// in the 64-bit case, for the same reason: dropping the guard clears the preempt count, and the
/// scheduling tick is serviced on this path, so holding it across the call would make every handler
/// unpreemptable and stop the machine multitasking. The table holds an [`Arc`] and the clone is taken
/// while the lock is held, so an unregister that lands part way through a handler cannot free the
/// closure out from under the call.
pub extern "x86-interrupt" fn generic_irq<const T: u8>(_: u32) {
    crate::common::irq_enter();
    let handler = {
        let slot = super::IRQ_HANDLERS[T as usize].sync_lock();
        slot.as_ref().map(Arc::clone)
    };
    if let Some(handler) = handler {
        handler.call();
    }
    // The end of interrupt goes last. A level sensitive line is still asserted until the device
    // acknowledges its own cause register, so acknowledging at the controller first makes the
    // controller redeliver the event that is being serviced.
    finish_irq(T);
    crate::common::irq_exit();
}

/// The entry point for a software interrupt raised by an `int` instruction.
///
/// This is [generic_irq] without the end of interrupt. The vector was not raised by the interrupt
/// controller, so there is nothing to acknowledge, and writing one anyway would retire whichever
/// hardware interrupt really is in service at the time.
pub extern "x86-interrupt" fn generic_soft_irq<const T: u8>(_: u32) {
    crate::common::irq_enter();
    let handler = {
        let slot = super::SOFT_IRQ_HANDLERS[T as usize].sync_lock();
        slot.as_ref().map(Arc::clone)
    };
    if let Some(handler) = handler {
        handler.call();
    }
    crate::common::irq_exit();
}

#[repr(align(16))]
#[derive(Copy, Clone)]
#[allow(unused)]
/// A structure for testing
struct Big {
    /// Some data to take up space
    data: u128,
}

/// Aml processing struct
pub struct AmlHandler {}

/// The holder for acpi stuff
pub enum AcpiStuff {
    /// Holds the acpi object
    Handler(super::Acpi),
    /// The acpi object with a table
    HandlerWithTable {
        /// The acpi object
        acpi: super::Acpi,
        /// The table set
        table: acpi::AcpiTables<super::Acpi>,
    },
    /// Holds the platform info object
    Platform(acpi::platform::AcpiPlatform<super::Acpi>),
}

impl AcpiStuff {
    /// Convert to a platform
    pub fn to_platform(self) -> Self {
        match self {
            Self::Handler(_acpi) => panic!(),
            Self::HandlerWithTable { acpi, table } => {
                let p = acpi::platform::AcpiPlatform::new(table, acpi).unwrap();
                crate::VGA
                    .print_fixed_str(doors_macros2::fixed_string_format!("pi: is {:p}\r\n", &p));
                Self::Platform(p)
            }
            Self::Platform(acpi_platform) => Self::Platform(acpi_platform),
        }
    }

    /// Get the platform
    pub fn platform(&self) -> Option<&acpi::platform::AcpiPlatform<super::Acpi>> {
        match self {
            Self::Handler(_acpi) => None,
            Self::HandlerWithTable { acpi: _, table: _ } => None,
            Self::Platform(acpi_platform) => Some(&acpi_platform),
        }
    }

    /// Get the optional table
    pub fn table(&self) -> Option<&acpi::AcpiTables<super::Acpi>> {
        match self {
            Self::Handler(_acpi) => None,
            Self::HandlerWithTable { acpi: _, table } => Some(table),
            Self::Platform(acpi_platform) => Some(&acpi_platform.tables),
        }
    }

    /// Adds the acpi table if necessary
    pub fn add_table(self, table: acpi::AcpiTables<super::Acpi>) -> Self {
        match self {
            Self::Handler(acpi) => Self::HandlerWithTable { acpi, table },
            Self::HandlerWithTable { acpi, table } => Self::HandlerWithTable { acpi, table },
            Self::Platform(_acpi_platform) => panic!(),
        }
    }

    /// Get the acpi handler
    pub fn handler(&self) -> &super::Acpi {
        match self {
            Self::Handler(acpi) => acpi,
            Self::HandlerWithTable { acpi, table: _ } => acpi,
            Self::Platform(acpi_platform) => &acpi_platform.handler,
        }
    }

    /// Get the acpi handler, mutably
    pub fn handler_mut(&mut self) -> &mut super::Acpi {
        match self {
            AcpiStuff::Handler(acpi) => acpi,
            Self::HandlerWithTable { acpi, table: _ } => acpi,
            AcpiStuff::Platform(acpi_platform) => &mut acpi_platform.handler,
        }
    }
}

/// The system boot structure
#[doors_macros::config_check_struct]
#[allow(unused)]
pub struct X86System<'a> {
    /// Used for information regarding the bootup of the kernel
    pub boot_info: multiboot2::BootInformation<'a>,
    #[doorsconfig = "acpi"]
    /// Used for acpi
    pub acpi: Option<AcpiStuff>,
    /// The stack beginning
    stack_start: usize,
}

impl crate::kernel::SystemTrait for LockedArc<X86System<'_>> {
    fn breakpoint(&self) -> Option<u8> {
        Some(0xcc)
    }

    fn create_process(&self, b: &object::File) -> Result<(), ()> {
        use object::Object;
        let text = b.section_by_name(".text");
        use object::ObjectSection;
        PAGE_ALLOCATOR.sync_lock().debug();
        if let Some(text) = text {
            crate::VGA.print_str(&alloc::format!(
                "About to run user process at {:x} {:x}\r\n",
                text.address(),
                USER_SPACE_START
            ));
            if text.address() == USER_SPACE_START as u64 {
                if let Ok(data) = text.data() {
                    PAGE_ALLOCATOR.debug();
                    let mut pt = PAGING_MANAGER.sync_lock().new_table();
                    PAGE_ALLOCATOR.debug();
                    crate::VGA.print_str(&alloc::format!(
                        "About to map pages with {} bytes for user process\r\n",
                        data.len()
                    ));
                    crate::VGA.print_str("Installing page table for user process\r\n");
                    unsafe {
                        pt.install();
                    }
                    for i in (0..data.len()).step_by(core::mem::size_of::<memory::Page>()) {
                        let user_address = i + USER_SPACE_START;
                        crate::VGA.print_str(&alloc::format!(
                            "About to map page {:x} at {:x}...",
                            i,
                            user_address
                        ));
                        pt.map_new_page(user_address)
                            .inspect(|_| crate::VGA.print_str("OK\r\n"))
                            // The `?` is what reports this failure to the caller, which is precisely
                            // what the `loop {}` that used to sit here prevented: a user process
                            // whose pages could not be mapped hung the whole machine ahead of its own
                            // error handling.
                            .inspect_err(|_| crate::VGA.print_str("ERR\r\n"))?;
                        crate::VGA.print_str("Mapped a user page\r\n");
                    }
                    crate::VGA.print_str("About to copy data for user process\r\n");
                    let user_chunk = unsafe {
                        core::slice::from_raw_parts_mut(USER_SPACE_START as *mut u8, data.len())
                    };
                    let entry_addr = b.entry() as usize;
                    crate::VGA.print_str(&alloc::format!(
                        "About to run user program at {:x}\r\n",
                        entry_addr
                    ));
                    if (USER_SPACE_START..USER_SPACE_START + data.len()).contains(&entry_addr) {
                        user_chunk.copy_from_slice(data);
                        crate::VGA.print_str("About to spawn user thread\r\n");
                        let ptr = b.entry() as *const ();
                        let user_code: fn() = unsafe { core::mem::transmute(ptr) };
                        crate::scheduler::SCHEDULER
                            .read()
                            .as_ref()
                            .unwrap()
                            .spawn_thread(user_code);
                    } else {
                        crate::VGA.print_str(&alloc::format!(
                            "ERROR Start address {:x} not within {:x}..{:x}\r\n",
                            entry_addr,
                            USER_SPACE_START,
                            USER_SPACE_START + data.len()
                        ));
                    }
                }
            } else {
                crate::VGA.print_str(&alloc::format!(
                    "Text address is at {:x}\r\n",
                    text.address()
                ));
            }
        } else {
            crate::VGA.print_str("Text segment not found in object\r\n");
        }
        Ok(())
    }

    fn register_exception_handler<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        exception: u8,
        handler: F,
    ) -> bool {
        let a = Arc::new(SharedHandler::new(handler));
        let mut irqs = super::EXCEPTION_HANDLERS[exception as usize].sync_lock();
        if irqs.is_none() {
            irqs.replace(a);
            true
        } else {
            false
        }
    }

    unsafe fn unregister_exception_handler(&self, exception: u8) {
        let mut irqs = super::EXCEPTION_HANDLERS[exception as usize].sync_lock();
        irqs.take();
    }

    fn get_software_interrupt<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        h: F,
    ) -> Option<kernel::SoftwareInterrupt> {
        for i in (0..super::SOFT_IRQ_COUNT).rev() {
            let mut handle = super::SOFT_IRQ_HANDLERS[i].sync_lock();
            if handle.is_none() {
                let h = Arc::new(SharedHandler::new(h));
                *handle = Some(h);
                // The idt dispatches on the vector, so the handle carries the vector rather than
                // the index of its slot in the table.
                return Some(kernel::SoftwareInterrupt::X86_32(
                    crate::kernel::x86::SoftIrq {
                        irq: super::SOFT_IRQ_BASE + i as u8,
                    },
                ));
            }
        }
        None
    }

    fn enable_interrupts(&self) {
        unsafe { x86::irq::enable() };
    }

    fn disable_interrupts(&self) {
        unsafe { x86::irq::disable() };
    }

    fn interrupts_enabled(&self) -> bool {
        // Read the raw flags for the same reason `finish_irq` does: the crate accessors model only
        // the bits they know about.
        let f: u32;
        // SAFETY: pushfd/popfd move only the flags register through a general purpose register, and
        // the value read here is discarded.
        unsafe { core::arch::asm!("pushfd", "pop {f}", f = out(reg) f) };
        f & 0x200 != 0
    }

    fn enable_irq(&self, irq: u8) {
        self.disable_interrupts_for(|| {
            let p = crate::kernel::INTERRUPT_CONTROLLER.read();
            if let Some(p) = p.as_ref() {
                p.enable_irq_sync(irq)
            }
        });
    }

    doors_macros::todo_item!("Add code for unregistering an irq handler");
    doors_macros::todo_item!("Return a Result here to detect shared irq attempts");
    fn register_irq_handler<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        irq: u8,
        handler: F,
    ) -> bool {
        let a = Arc::new(SharedHandler::new(handler));
        let mut irqs = super::IRQ_HANDLERS[irq as usize].sync_lock();
        if irqs.is_none() {
            irqs.replace(a);
            true
        } else {
            false
        }
    }

    unsafe fn unregister_irq_handler(&self, irq: u8) {
        let mut irqs = super::IRQ_HANDLERS[irq as usize].sync_lock();
        irqs.take();
    }

    fn disable_irq(&self, irq: u8) {
        self.disable_interrupts_for(|| {
            let p = crate::kernel::INTERRUPT_CONTROLLER.read();
            if let Some(p) = p.as_ref() {
                p.disable_irq_sync(irq)
            }
        });
    }

    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    async fn acpi_debug(&self) {
        crate::VGA.print_str_async("ACPI INFORMATION\r\n").await;
    }

    fn init(&self) {
        super::setup_timers();
        super::setup_serial();

        super::serial_interrupts();
        let aml_handler = Box::new(AmlHandler {});
        let mut aml = aml::AmlContext::new(aml_handler, aml::DebugVerbosity::All);

        doors_macros::config_check_bool!(acpi, {
            self.handle_acpi(&mut aml);
        });
    }

    fn main_stack(&self) -> (usize, usize) {
        let s = self.sync_lock();
        (s.stack_start as usize, MAIN_STACK_SIZE as usize)
    }
}

impl acpi::Handler for super::Acpi {
    unsafe fn map_physical_region<T>(
        &self,
        physical_address: usize,
        size: usize,
    ) -> acpi::PhysicalMapping<Self, T> {
        let size = if size < core::mem::size_of::<T>() {
            core::mem::size_of::<T>()
        } else {
            size
        };
        if physical_address == 0 {
            panic!("Received a null pointer request size");
        }
        if physical_address < (1 << 22) {
            acpi::PhysicalMapping {
                physical_start: physical_address,
                virtual_start: NonNull::new(physical_address as *mut T).unwrap(),
                region_length: size,
                mapped_length: size,
                handler: self.clone(),
            }
        } else {
            let size_before_allocation = physical_address % core::mem::size_of::<memory::Page>();
            let end_remainder =
                (size_before_allocation + size) % core::mem::size_of::<memory::Page>();
            let size_after_allocation = if end_remainder > 0 {
                core::mem::size_of::<memory::Page>() - end_remainder
            } else {
                0
            };
            let start = physical_address - size_before_allocation;
            let realsize = size_before_allocation + size + size_after_allocation + 0x1000;

            let layout = core::alloc::Layout::from_size_align(
                realsize,
                core::mem::size_of::<memory::Page>(),
            )
            .unwrap();
            let buf = self.vmm.allocate(layout).unwrap();
            let bufaddr = crate::slice_address(buf.as_ref());

            let mut p = self.pageman.sync_lock();
            let e = p.map_addresses_read_only(bufaddr, start, realsize);
            if e.is_err() {
                panic!("Unable to map acpi memory\r\n");
            }
            let vstart = bufaddr + size_before_allocation;

            acpi::PhysicalMapping {
                physical_start: physical_address,
                virtual_start: NonNull::new((vstart) as *mut T).unwrap(),
                region_length: size,
                mapped_length: size + size_after_allocation + 0x1000,
                handler: self.clone(),
            }
        }
    }

    fn unmap_physical_region<T>(region: &acpi::PhysicalMapping<Self, T>) {
        if region.physical_start >= (1 << 22) {
            let mut p = region.handler.pageman.sync_lock();
            let s = region.virtual_start.as_ptr() as usize;
            let s = s - s % core::mem::size_of::<memory::Page>();
            let length = region.mapped_length;
            p.unmap_mapped_pages(s, length);
            let ptr = s as *mut u8;
            let layout =
                core::alloc::Layout::from_size_align(length, core::mem::size_of::<memory::Page>())
                    .unwrap();
            unsafe {
                region
                    .handler
                    .vmm
                    .deallocate(NonNull::new_unchecked(ptr), layout)
            };
        }
    }

    fn nanos_since_boot(&self) -> u64 {
        todo!()
    }

    fn create_mutex(&self) -> acpi::Handle {
        todo!()
    }

    fn acquire(&self, mutex: acpi::Handle, timeout: u16) -> Result<(), acpi::aml::AmlError> {
        todo!()
    }

    fn release(&self, mutex: acpi::Handle) {
        todo!()
    }

    fn sleep(&self, _milliseconds: u64) {
        todo!()
    }

    fn stall(&self, _microseconds: u64) {
        todo!()
    }

    fn read_u8(&self, _address: usize) -> u8 {
        crate::VGA.print_str("r1\r\n");
        todo!()
    }

    fn read_u16(&self, _address: usize) -> u16 {
        crate::VGA.print_str("r2\r\n");
        todo!()
    }

    fn read_u32(&self, _address: usize) -> u32 {
        crate::VGA.print_str("r3\r\n");
        todo!()
    }

    fn read_u64(&self, _address: usize) -> u64 {
        crate::VGA.print_str("r4\r\n");
        todo!()
    }

    fn write_u8(&self, _address: usize, _value: u8) {
        crate::VGA.print_str("w1\r\n");
        todo!()
    }

    fn write_u16(&self, _address: usize, _value: u16) {
        crate::VGA.print_str("w2\r\n");
        todo!()
    }

    fn write_u32(&self, _address: usize, _value: u32) {
        crate::VGA.print_str("w3\r\n");
        todo!()
    }

    fn write_u64(&self, _address: usize, _value: u64) {
        crate::VGA.print_str("w4\r\n");
        todo!()
    }

    fn read_io_u8(&self, _port: u16) -> u8 {
        crate::VGA.print_str("i1\r\n");
        todo!()
    }

    fn read_io_u16(&self, _port: u16) -> u16 {
        crate::VGA.print_str("i2\r\n");
        todo!()
    }

    fn read_io_u32(&self, _port: u16) -> u32 {
        crate::VGA.print_str("i3\r\n");
        todo!()
    }

    fn write_io_u8(&self, _port: u16, _value: u8) {
        crate::VGA.print_str("o1\r\n");
        todo!()
    }

    fn write_io_u16(&self, _port: u16, _value: u16) {
        crate::VGA.print_str("o2\r\n");
        todo!()
    }

    fn write_io_u32(&self, _port: u16, _value: u32) {
        crate::VGA.print_str("o3\r\n");
        todo!()
    }

    fn read_pci_u8(&self, address: acpi::PciAddress, offset: u16) -> u8 {
        crate::VGA.print_str("pr1\r\n");
        todo!()
    }

    fn read_pci_u16(&self, address: acpi::PciAddress, offset: u16) -> u16 {
        crate::VGA.print_str("pr1\r\n");
        todo!()
    }

    fn read_pci_u32(&self, address: acpi::PciAddress, offset: u16) -> u32 {
        crate::VGA.print_str("pr1\r\n");
        todo!()
    }

    fn write_pci_u8(&self, address: acpi::PciAddress, offset: u16, value: u8) {
        crate::VGA.print_str("pr1\r\n");
        todo!()
    }

    fn write_pci_u16(&self, address: acpi::PciAddress, offset: u16, value: u16) {
        crate::VGA.print_str("pr1\r\n");
        todo!()
    }

    fn write_pci_u32(&self, address: acpi::PciAddress, offset: u16, value: u32) {
        crate::VGA.print_str("pr1\r\n");
        todo!()
    }
}

core::arch::global_asm!(include_str!("boot.s"));

/// The virtual memory allocator. Deleted space from this may not be reclaimable.
pub static VIRTUAL_MEMORY_ALLOCATOR: crate::Locked<memory::BumpAllocator> =
    crate::Locked::new(memory::BumpAllocator::new(0x1000));

/// The physical memory manager for the system
pub static PAGE_ALLOCATOR: crate::Locked<memory::SimpleMemoryManager> =
    crate::Locked::new(memory::SimpleMemoryManager::new(&VIRTUAL_MEMORY_ALLOCATOR));

/// The paging manager, which controls the memory management unit. Responsible for mapping virtual memory addresses to physical addresses.
pub static PAGING_MANAGER: crate::Locked<memory::PagingTableManager> =
    crate::Locked::new(memory::PagingTableManager::new(&PAGE_ALLOCATOR));

/// The interrupt descriptor table for the system
pub static INTERRUPT_DESCRIPTOR_TABLE: crate::Locked<InterruptDescriptorTable> =
    crate::Locked::new(InterruptDescriptorTable::new());

/// The entry point for the 32 bit x86 kernel
#[no_mangle]
pub extern "C" fn start32() -> ! {
    let boot_info_addr = unsafe { super::MULTIBOOT2_DATA as usize };
    let boot_info = unsafe {
        multiboot2::BootInformation::load(
            boot_info_addr as *const multiboot2::BootInformationHeader,
        )
        .unwrap()
    };
    let start_kernel = unsafe { &super::START_OF_KERNEL } as *const u8 as usize;
    let end_kernel = unsafe { &super::END_OF_KERNEL } as *const u8 as usize;

    let stack_end = unsafe { super::INITIAL_STACK as usize };
    let stack_size = MAIN_STACK_SIZE as usize;

    let b = unsafe { &memory::TABLE3 } as *const u64 as usize;
    let c = unsafe { &memory::TABLE2 } as *const u64 as usize;
    let d = unsafe { &memory::TABLE1 } as *const u64 as usize;
    let page_entries = [
        memory::PageTableModifierData {
            virt: 0x400000,
            entry: b,
        },
        memory::PageTableModifierData {
            virt: 0x401000,
            entry: c,
        },
        memory::PageTableModifierData {
            virt: 0x402000,
            entry: d,
        },
    ];

    super::start_common1(
        start_kernel,
        end_kernel,
        &boot_info,
        stack_end,
        stack_size,
        &memory::PAGE_DIRECTORY_BOOT1 as *const memory::PageTable as usize,
        &page_entries,
    );

    {
        let mut idt = INTERRUPT_DESCRIPTOR_TABLE.sync_lock();
        unsafe {
            install_debug_entries(&mut idt);
            idt.set_handler_without_arg(0, divide_by_zero_exception);
            idt.set_handler_without_arg(6, invalid_opcode_exception);
            idt.set_handler(8, double_fault_exception);
            idt.set_handler(11, segment_not_present_exception);
            idt.set_handler(13, gpf_exception);
            idt.set_handler(14, page_fault_exception);
            idt.set_handler_without_arg(0x20, generic_irq::<0>);
            idt.set_handler_without_arg(0x21, generic_irq::<1>);
            idt.set_handler_without_arg(0x22, generic_irq::<2>);
            idt.set_handler_without_arg(0x23, generic_irq::<3>);
            idt.set_handler_without_arg(0x24, generic_irq::<4>);
            idt.set_handler_without_arg(0x25, generic_irq::<5>);
            idt.set_handler_without_arg(0x26, generic_irq::<6>);
            idt.set_handler_without_arg(0x27, generic_irq::<7>);
            idt.set_handler_without_arg(0x28, generic_irq::<8>);
            idt.set_handler_without_arg(0x29, generic_irq::<9>);
            idt.set_handler_without_arg(0x2a, generic_irq::<10>);
            idt.set_handler_without_arg(0x2b, generic_irq::<11>);
            idt.set_handler_without_arg(0x2c, generic_irq::<12>);
            idt.set_handler_without_arg(0x2d, generic_irq::<13>);
            idt.set_handler_without_arg(0x2e, generic_irq::<14>);
            idt.set_handler_without_arg(0x2f, generic_irq::<15>);
            idt.set_handler_without_arg(0xf0, generic_soft_irq::<0>);
            idt.set_handler_without_arg(0xf1, generic_soft_irq::<1>);
            idt.set_handler_without_arg(0xf2, generic_soft_irq::<2>);
            idt.set_handler_without_arg(0xf3, generic_soft_irq::<3>);
            idt.set_handler_without_arg(0xf4, generic_soft_irq::<4>);
            idt.set_handler_without_arg(0xf5, generic_soft_irq::<5>);
            idt.set_handler_without_arg(0xf6, generic_soft_irq::<6>);
            idt.set_handler_without_arg(0xf7, generic_soft_irq::<7>);
            idt.set_handler_without_arg(0xf8, generic_soft_irq::<8>);
            idt.set_handler_without_arg(0xf9, generic_soft_irq::<9>);
            idt.set_handler_without_arg(0xfa, generic_soft_irq::<10>);
            idt.set_handler_without_arg(0xfb, generic_soft_irq::<11>);
            idt.set_handler_without_arg(0xfc, generic_soft_irq::<12>);
            idt.set_handler_without_arg(0xfd, generic_soft_irq::<13>);
            idt.set_handler_without_arg(0xfe, generic_soft_irq::<14>);
            idt.set_handler_without_arg(0xff, generic_soft_irq::<15>);
        }
    }

    let mut sys = {
        doors_macros::config_build_struct! {
            X86System {
                boot_info: boot_info,
                #[doorsconfig = "acpi"]
                acpi: Some(AcpiStuff::Handler(super::Acpi {
                    pageman: &PAGING_MANAGER,
                    vmm: &VIRTUAL_MEMORY_ALLOCATOR,
                })),
                stack_start: stack_end - stack_size,
            }
        }
    };
    sys.load_acpi();
    unsafe {
        INTERRUPT_DESCRIPTOR_TABLE.sync_lock().load_unsafe();
    }

    *crate::SYSTEM.write() = kernel::System::X86_32(crate::LockedArc::new(sys));
    super::main_boot();
}
