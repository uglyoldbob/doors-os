//! X86 64 bit specific scheduler code

use core::arch::naked_asm;

use crate::gdbstub::x86::reg::X86_64CoreRegs;
use alloc::vec::Vec;

/// The type for the cr3 register
pub struct PageTableData(u64);

impl PageTableData {
    /// Read the current cr3 from the processor
    pub fn from_current() -> Self {
        let (cr3, _) = x86_64::registers::control::Cr3::read();
        let cr3 = cr3.start_address().as_u64();
        Self(cr3)
    }

    /// Install the page table data, if necessary
    pub fn install(&self) {
        let (cr3, _) = x86_64::registers::control::Cr3::read();
        let cr3 = cr3.start_address().as_u64();
        if cr3 != self.0 {
            let pa = unsafe { x86_64::PhysAddr::new_unsafe(self.0) };
            let pf =
                unsafe { x86_64::structures::paging::PhysFrame::from_start_address_unchecked(pa) };
            unsafe {
                x86_64::registers::control::Cr3::write(
                    pf,
                    x86_64::registers::control::Cr3Flags::PAGE_LEVEL_CACHE_DISABLE,
                );
            }
        }
    }
}

/// The saved context for a thread
#[derive(Debug, Default)]
#[repr(C)]
pub struct Context {
    /// rsp register
    pub rsp: u64,
    /// r13 register
    pub r13: u64,
    /// The spin lock nesting count of this context
    pub preempt: usize,
    /// How many interrupt handlers this context is inside. Saved and restored with the context for
    /// the same reason as the count above, and read by the gdbstub to decide whether this context
    /// can be stopped for a debugger (see [crate::gdbstub::trap]).
    pub irq: usize,
}

/// The context for a thread that lives on the stack
#[derive(Debug, Default)]
#[repr(C)]
pub struct StackContext {
    /// rax register
    pub rax: u64,
    /// rbx register
    pub rbx: u64,
    /// rcx register
    pub rcx: u64,
    /// rdx register
    pub rdx: u64,
    /// r8 register
    pub r8: u64,
    /// r9 register
    pub r9: u64,
    /// r10 register
    pub r10: u64,
    /// r11 register
    pub r11: u64,
    /// r12 register
    pub r12: u64,
    /// r14 register
    pub r14: u64,
    /// r15 register
    pub r15: u64,
    /// rflags register
    pub rflags: u64,
    /// rsi register
    pub rsi: u64,
    /// rdi register
    pub rdi: u64,
    /// rbp register
    pub rbp: u64,
    /// rip register
    pub rip: u64,
}

/// The size of the stack for new tasks, in number of stack entries, not bytes.
const STACK_SIZE: usize = 1024;

/// The byte offsets, measured from the stack pointer a task saves in [Context::rsp], of the
/// registers left on that task's stack.
///
/// This is the frame [super::Task::new] builds, which is the layout the kernel itself defines: the
/// scheduler's swap lands on [thread_wrapper] at offset 0, which unwinds the six callee-saved
/// registers, and the mocked return into the interrupt entry leaves the register block that
/// [irq_finisher] pops followed by the iret frame. A task that has not been switched away from yet
/// still has exactly this on its stack, because nothing has overwritten it.
///
/// A task that a tick did preempt has the same register block, but above the scheduler and timer
/// frames that led to the switch, so its distance from the saved stack pointer depends on how the
/// compiler laid out those calls. Nothing here can follow that reliably, which is why the accesses
/// are bounds checked and why the values reported for a preempted task may be the stale contents of
/// the region rather than its registers.
mod frame {
    /// rbx register, pushed by the swap.
    pub const RBX: u64 = 8;
    /// r12 register, pushed by the swap. r13 is not on the stack; it lives in [super::Context].
    pub const R12: u64 = 16;
    /// r14 register, pushed by the swap.
    pub const R14: u64 = 32;
    /// r15 register, pushed by the swap.
    pub const R15: u64 = 40;
    /// Start of the register block the interrupt entry pushes.
    pub const RAX: u64 = 72;
    /// rcx register.
    pub const RCX: u64 = 80;
    /// rdx register.
    pub const RDX: u64 = 88;
    /// rsi register.
    pub const RSI: u64 = 96;
    /// rdi register.
    pub const RDI: u64 = 104;
    /// r8 register.
    pub const R8: u64 = 112;
    /// r9 register.
    pub const R9: u64 = 120;
    /// r10 register.
    pub const R10: u64 = 128;
    /// r11 register.
    pub const R11: u64 = 136;
    /// rbp register, the last one pushed before the iret frame.
    pub const RBP: u64 = 144;
    /// rip register, the first word of the iret frame.
    pub const RIP: u64 = 152;
    /// rflags register, the third word of the iret frame.
    pub const RFLAGS: u64 = 168;
    /// The last byte of the frame, used to check that it is all present.
    pub const END: u64 = 176;
}

impl super::Task {
    /// Create a new task
    pub fn new(ptd: PageTableData, f: fn()) -> Self {
        let mut s = Stack::new(STACK_SIZE);
        let mut sc = StackContext::default();
        let mut c = Context::default();
        s.set_rsp(&mut c.rsp);
        sc.rax = 0x64;
        sc.rbx = 0x72;
        sc.rcx = 0x65;
        sc.rdx = 0x66;
        sc.r8 = 0x67;
        sc.r9 = 0x68;
        sc.r10 = 0x69;
        sc.r11 = 0x6a;
        sc.r12 = 0x6b;
        c.r13 = 0x6c;
        sc.r14 = 0x6d;
        sc.r15 = 0x6e;
        sc.rsi = 0x6f;
        sc.rdi = 0x70;
        sc.rip = 0x71;
        sc.rdi = f as *const () as u64;
        let start_eip = Self::task_runner as *const () as u64;
        s.push(&mut c.rsp, 0x10);
        let saved_rsp = c.rsp;
        s.push(&mut c.rsp, saved_rsp);
        s.push(&mut c.rsp, sc.rflags | 1 << 9);
        s.push(&mut c.rsp, 0x8);
        s.push(&mut c.rsp, start_eip);
        s.push(&mut c.rsp, sc.rbp);
        s.push(&mut c.rsp, sc.r11);
        s.push(&mut c.rsp, sc.r10);
        s.push(&mut c.rsp, sc.r9);
        s.push(&mut c.rsp, sc.r8);
        s.push(&mut c.rsp, sc.rdi);
        s.push(&mut c.rsp, sc.rsi);
        s.push(&mut c.rsp, sc.rdx);
        s.push(&mut c.rsp, sc.rcx);
        s.push(&mut c.rsp, sc.rax);
        s.push(&mut c.rsp, 43);
        let t = irq_finisher as *const () as u64;
        s.push(&mut c.rsp, t); // mocked end of the irq handler
        s.push(&mut c.rsp, sc.rbp);
        s.push(&mut c.rsp, sc.r15);
        s.push(&mut c.rsp, sc.r14);
        s.push(&mut c.rsp, c.r13);
        s.push(&mut c.rsp, sc.r12);
        s.push(&mut c.rsp, sc.rbx);

        s.push(&mut c.rsp, thread_wrapper as *const () as u64); // the mocked return for the scheduler
        sc.rbp = c.rsp;
        Self {
            context: Some(c),
            status: super::TaskStatus::Runnable,
            page_table_data: ptd,
            _f: Some(f),
            stack: Some(s),
        }
    }

    /// This function runs extra threads in the kernel, ending them gracefully when they are done (eventually)
    fn task_runner(main_func: fn()) -> ! {
        main_func();
        super::SCHEDULER.read().as_ref().unwrap().task_completed();
    }
}

impl Context {
    /// Write registers into the stack for a thread context
    ///
    /// Fails without writing anything when the frame the debugger's stack pointer describes is not
    /// entirely inside this task's stack. A debugger names a task by id and asks for these writes,
    /// and the stack pointer it returns may be one it read from a preempted task, so writing
    /// wherever the offsets land would corrupt the heap the stack was allocated from.
    ///
    /// The frame is written relative to the stack pointer supplied here rather than the saved one,
    /// because that pointer is what the next switch restores, and the registers restored with it are
    /// only the ones the task will actually resume with if both describe the same frame.
    pub fn stack_write(&mut self, stack: &mut Stack, regs: &X86_64CoreRegs) -> Result<(), ()> {
        let rsp = regs.regs[7];
        if !stack.covers(rsp, frame::END) {
            return Err(());
        }
        // The six callee-saved registers the swap pushes, of which r13 is not one of them: the swap
        // keeps it in the context itself, where thread_restore loads it from.
        stack.update(rsp + frame::RBX, regs.regs[1]);
        stack.update(rsp + frame::R12, regs.regs[12]);
        stack.update(rsp + frame::R14, regs.regs[14]);
        stack.update(rsp + frame::R15, regs.regs[15]);
        // The block the interrupt entry pushes, then the iret frame.
        stack.update(rsp + frame::RAX, regs.regs[0]);
        stack.update(rsp + frame::RCX, regs.regs[2]);
        stack.update(rsp + frame::RDX, regs.regs[3]);
        stack.update(rsp + frame::RSI, regs.regs[4]);
        stack.update(rsp + frame::RDI, regs.regs[5]);
        stack.update(rsp + frame::R8, regs.regs[8]);
        stack.update(rsp + frame::R9, regs.regs[9]);
        stack.update(rsp + frame::R10, regs.regs[10]);
        stack.update(rsp + frame::R11, regs.regs[11]);
        stack.update(rsp + frame::RBP, regs.regs[6]);
        stack.update(rsp + frame::RIP, regs.rip);
        stack.update(rsp + frame::RFLAGS, regs.eflags as u64);
        self.r13 = regs.regs[13];
        self.rsp = rsp;
        Ok(())
    }

    /// Read registers from the stack for a thread context
    ///
    /// Returns [None] when the frame the saved stack pointer describes is not entirely inside this
    /// task's stack, which means the pointer is not one the scheduler left there.
    pub fn stack_read(&self, stack: &Stack) -> Option<(&Context, StackContext)> {
        if !stack.covers(self.rsp, frame::END) {
            return None;
        }
        let mut sc = StackContext::default();
        // The six callee-saved registers the swap pushes. r13 comes from the context itself.
        sc.rbx = stack.reference(self.rsp + frame::RBX);
        sc.r12 = stack.reference(self.rsp + frame::R12);
        sc.r14 = stack.reference(self.rsp + frame::R14);
        sc.r15 = stack.reference(self.rsp + frame::R15);
        // The block the interrupt entry pushes, then the iret frame.
        sc.rax = stack.reference(self.rsp + frame::RAX);
        sc.rcx = stack.reference(self.rsp + frame::RCX);
        sc.rdx = stack.reference(self.rsp + frame::RDX);
        sc.rsi = stack.reference(self.rsp + frame::RSI);
        sc.rdi = stack.reference(self.rsp + frame::RDI);
        sc.r8 = stack.reference(self.rsp + frame::R8);
        sc.r9 = stack.reference(self.rsp + frame::R9);
        sc.r10 = stack.reference(self.rsp + frame::R10);
        sc.r11 = stack.reference(self.rsp + frame::R11);
        sc.rbp = stack.reference(self.rsp + frame::RBP);
        sc.rip = stack.reference(self.rsp + frame::RIP);
        sc.rflags = stack.reference(self.rsp + frame::RFLAGS);
        Some((self, sc))
    }

    /// Saves thread context that is not already on the stack, and the thread stack pointer
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn thread_restore(m: &Context) {
        naked_asm!(
            "\
            mov rsp, [rdi];\
            mov r13, [rdi+8];\
            ret;"
        );
    }

    /// Restores thread context not on the stack, and the thread stack pointer
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn thread_save(m: &mut Context) {
        naked_asm!(
            "\
            mov [rdi], rsp;\
            mov [rdi+8], r13;\
            ret;"
        );
    }
}

/// Stack storage for a task
pub struct Stack {
    /// The actual stack
    data: Vec<u64>,
}

impl Stack {
    /// Construct a new Self
    fn new(size: usize) -> Self {
        Self {
            data: alloc::vec![0; size],
        }
    }

    /// A helper for building a stack from an existing stack
    pub fn helper(stack_start: usize, stack_size: usize) -> Vec<u64> {
        unsafe { Vec::from_raw_parts(stack_start as *mut u64, stack_size / 8, stack_size / 8) }
    }

    /// Construct a stack from an existing stack
    pub fn from_existing(data: Vec<u64>) -> Self {
        Self { data }
    }

    /// Retrieve an item from the stack by absolute address
    fn reference(&self, addr: u64) -> u64 {
        let a = addr as *const u64;
        unsafe { *a }
    }

    /// Whether `len` bytes at an absolute address all lie inside this stack's storage.
    ///
    /// A saved stack pointer is only a number, and a debugger can name any task, so the region a
    /// frame is read from or written to has to be checked rather than trusted: an address past the
    /// end of the stack reaches whatever the allocator handed out next, and writing there corrupts
    /// it. The arithmetic is checked because an address near the top of the address space would
    /// otherwise wrap into a range that looks like it fits.
    fn covers(&self, addr: u64, len: u64) -> bool {
        let start = crate::slice_address(&self.data) as u64;
        let size = (self.data.len() * core::mem::size_of::<u64>()) as u64;
        match addr.checked_sub(start) {
            Some(offset) => matches!(offset.checked_add(len), Some(end) if end <= size),
            None => false,
        }
    }

    /// Update an item on the stack to the given value
    fn update(&mut self, addr: u64, val: u64) {
        let a = addr as *mut u64;
        unsafe { *a = val };
    }

    /// Set the rsp value to the end of the stack
    fn set_rsp(&self, rsp: &mut u64) {
        *rsp = (crate::slice_address(&self.data) + self.data.len() * core::mem::size_of::<u64>())
            as u64;
    }

    /// Push a value onto the stack
    fn push(&mut self, rsp: &mut u64, val: u64) {
        *rsp -= core::mem::size_of::<u64>() as u64;
        self.update(*rsp, val);
    }
}

/// Acknowledges the tick at the interrupt controller on the way into a task.
///
/// Every switch out of a task happens inside the scheduling tick's handler
/// ([super::Scheduler::handle_interrupt]), which leaves the interrupt by restoring another
/// context rather than by returning, so the `finish_irq` at the tail of the irq handler is never
/// reached. A task that an earlier tick switched out performs that acknowledgement when it is
/// resumed, because its saved stack pointer still points into the middle of the handler, but a
/// task entering for the first time ends its way here instead, and without this call the
/// controller is left holding the tick in service. On the local apic that raises the processor
/// priority to the timer's class, which stops the tick and everything else in vectors 32 through
/// 39 until an unrelated device acknowledges the stale interrupt by accident.
extern "C" fn end_of_interrupt() {
    crate::boot::x86::boot::finish_irq(super::TICK_IRQ);
}

/// The finishing function for irq handlers
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn irq_finisher(irqnum: u8) -> ! {
    naked_asm!(
        "\
        mov rbp, rsp;\
        and rsp, -16;\
        call {end_of_interrupt};\
        mov rsp, rbp;\
        add rsp, 8;\
        pop rax;\
        pop rcx;\
        pop rdx;\
        pop rsi;\
        pop rdi;\
        pop r8;\
        pop r9;\
        pop r10;\
        pop r11;\
        pop rbp;\
        iretq",
        end_of_interrupt = sym end_of_interrupt
    )
}

doors_macros::todo_item!("Get rid of this function and merge functionality into irq_finisher");
/// The thread wrapper function for starting a thread
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn thread_wrapper() -> ! {
    naked_asm!(
        "\
        pop rbx;\
        pop r12;\
        pop r13;\
        pop r14;\
        pop r15;\
        pop rbp;\
        ret;"
    );
}
