//! X86 32 bit specific scheduler code

use core::arch::naked_asm;

use crate::gdbstub::x86::reg::X86CoreRegs;
use alloc::vec::Vec;

/// The type for the cr3 register
pub struct PageTableData(u32);

impl PageTableData {
    /// Read the current cr3 from the processor
    pub fn from_current() -> Self {
        Self(unsafe { x86::controlregs::cr3() } as u32)
    }

    /// Install the page table data, if necessary
    pub fn install(&self) {
        let cr3 = unsafe { x86::controlregs::cr3() } as u32;
        if cr3 != self.0 {
            unsafe { x86::controlregs::cr3_write(self.0 as u64) };
        }
    }
}

/// The saved context for a thread
#[derive(Debug, Default)]
#[repr(C)]
pub struct Context {
    /// esp register
    pub esp: u32,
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
    /// eax register
    pub eax: u32,
    /// ebx register
    pub ebx: u32,
    /// ecx register
    pub ecx: u32,
    /// edx register
    pub edx: u32,
    /// eflags register
    pub eflags: u32,
    /// rsi register
    pub esi: u32,
    /// edi register
    pub edi: u32,
    /// ebp register
    pub ebp: u32,
    /// eip register
    pub eip: u32,
}

/// The size of the stack for new tasks, in number of stack entries, not bytes.
const STACK_SIZE: usize = 1024;

/// The byte offsets, measured from the stack pointer a task saves in [Context::esp], of the
/// registers left on that task's stack.
///
/// This is the frame [super::Task::new] builds and [irq_finisher] unwinds, and it is what a task
/// that has not been switched away from yet still has on its stack.
///
/// A task that a tick did preempt has the same block, but above the scheduler and timer frames that
/// led to the switch, so its distance from the saved stack pointer depends on how the compiler laid
/// out those calls. Nothing here can follow that reliably, which is why the accesses are bounds
/// checked and why the values reported for a preempted task may be the stale contents of the region
/// rather than its registers.
mod frame {
    /// ebx register, pushed by the swap.
    pub const EBX: u32 = 4;
    /// Start of the register block the interrupt entry pushes.
    pub const EAX: u32 = 8;
    /// ecx register.
    pub const ECX: u32 = 12;
    /// edx register.
    pub const EDX: u32 = 16;
    /// esi register.
    pub const ESI: u32 = 20;
    /// edi register.
    pub const EDI: u32 = 24;
    /// ebp register, the last one pushed before the iret frame.
    pub const EBP: u32 = 28;
    /// eip register, the first word of the iret frame.
    pub const EIP: u32 = 32;
    /// eflags register, the third word of the iret frame.
    pub const EFLAGS: u32 = 40;
    /// The last byte of the frame, used to check that it is all present.
    pub const END: u32 = 44;
}

impl super::Task {
    /// Create a new task
    pub fn new(ptd: PageTableData, f: fn()) -> Self {
        let mut s = Stack::new(STACK_SIZE);
        let mut sc = StackContext::default();
        let mut c = Context::default();
        s.set_rsp(&mut c.esp);
        sc.eax = f as *const () as u32;
        sc.ebx = 0x64;
        sc.ecx = 0x65;
        sc.edx = 0x66;
        sc.esi = 0x6f;
        sc.edi = 0x70;
        sc.eip = 0x71;
        sc.ebp = 0x72;
        sc.edi = 0x73;
        let start_eip = Self::task_runner as *const () as u32;
        s.push(&mut c.esp, sc.eflags | 1 << 9);
        s.push(&mut c.esp, 8);
        s.push(&mut c.esp, start_eip as u32);
        s.push(&mut c.esp, sc.ebp);
        s.push(&mut c.esp, sc.edi);
        s.push(&mut c.esp, sc.esi);
        s.push(&mut c.esp, sc.edx);
        s.push(&mut c.esp, sc.ecx);
        s.push(&mut c.esp, sc.eax);
        s.push(&mut c.esp, sc.ebx);

        s.push(&mut c.esp, irq_finisher as *const () as u32); // the mocked return for the scheduler
        sc.ebp = c.esp;
        let s = Self {
            context: Some(c),
            status: super::TaskStatus::Runnable,
            _f: Some(f),
            page_table_data: ptd,
            stack: Some(s),
        };
        s
    }

    /// This function runs extra threads in the kernel, ending them gracefully when they are done (eventually)
    fn task_runner() {
        unsafe { core::arch::asm!("call eax;") };
        super::SCHEDULER.read().as_ref().unwrap().task_completed();
    }
}

impl Context {
    /// Write registers into the stack for a thread context
    ///
    /// Fails without writing anything when the frame the debugger's stack pointer describes is not
    /// entirely inside this task's stack, because writing wherever the offsets land would corrupt
    /// the heap the stack was allocated from. The frame is written relative to the stack pointer
    /// supplied here rather than the saved one, since that pointer is what the next switch restores.
    pub fn stack_write(&mut self, stack: &mut Stack, regs: &X86CoreRegs) -> Result<(), ()> {
        let esp = regs.esp;
        if !stack.covers(esp, frame::END) {
            return Err(());
        }
        stack.update(esp + frame::EBX, regs.ebx);
        stack.update(esp + frame::EAX, regs.eax);
        stack.update(esp + frame::ECX, regs.ecx);
        stack.update(esp + frame::EDX, regs.edx);
        stack.update(esp + frame::ESI, regs.esi);
        stack.update(esp + frame::EDI, regs.edi);
        stack.update(esp + frame::EBP, regs.ebp);
        stack.update(esp + frame::EIP, regs.eip);
        stack.update(esp + frame::EFLAGS, regs.eflags as u32);
        self.esp = esp;
        Ok(())
    }

    /// Read registers from the stack for a thread context
    ///
    /// Returns [None] when the frame the saved stack pointer describes is not entirely inside this
    /// task's stack, which means the pointer is not one the scheduler left there.
    pub fn stack_read(&self, stack: &Stack) -> Option<(&Context, StackContext)> {
        if !stack.covers(self.esp, frame::END) {
            return None;
        }
        let mut sc = StackContext::default();
        sc.ebx = stack.reference(self.esp + frame::EBX);
        sc.eax = stack.reference(self.esp + frame::EAX);
        sc.ecx = stack.reference(self.esp + frame::ECX);
        sc.edx = stack.reference(self.esp + frame::EDX);
        sc.esi = stack.reference(self.esp + frame::ESI);
        sc.edi = stack.reference(self.esp + frame::EDI);
        sc.ebp = stack.reference(self.esp + frame::EBP);
        sc.eip = stack.reference(self.esp + frame::EIP);
        sc.eflags = stack.reference(self.esp + frame::EFLAGS);
        Some((self, sc))
    }

    /// Restores thread context not on the stack, and the thread stack pointer
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn thread_restore(m: &Context) {
        naked_asm!(
            "\
            mov esp, [eax];\
            ret;"
        );
    }

    /// Saves thread context that is not already on the stack, and the thread stack pointer
    #[unsafe(naked)]
    pub(crate) unsafe extern "C" fn thread_save(m: &mut Context) {
        naked_asm!(
            "\
            mov [eax], esp;\
            ret;"
        );
    }
}

/// Stack storage for a task
pub struct Stack {
    /// The actual stack
    data: Vec<u32>,
}

impl Stack {
    /// Construct a new Self
    fn new(size: usize) -> Self {
        let mut s = Vec::with_capacity(size);
        for _ in 0..size {
            s.push(0);
        }
        Self { data: s }
    }

    /// A helper for building a stack from an existing stack
    pub fn helper(stack_start: usize, stack_size: usize) -> Vec<u32> {
        unsafe { Vec::from_raw_parts(stack_start as *mut u32, stack_size / 4, stack_size / 4) }
    }

    /// Construct a stack from an existing stack
    pub fn from_existing(data: Vec<u32>) -> Self {
        Self { data }
    }

    /// Retrieve an item from the stack by absolute address
    fn reference(&self, addr: u32) -> u32 {
        let a = addr as *const u32;
        unsafe { *a }
    }

    /// Whether `len` bytes at an absolute address all lie inside this stack's storage.
    ///
    /// A saved stack pointer is only a number, and a debugger can name any task, so the region a
    /// frame is read from or written to has to be checked rather than trusted: an address past the
    /// end of the stack reaches whatever the allocator handed out next, and writing there corrupts
    /// it. The arithmetic is checked because an address near the top of the address space would
    /// otherwise wrap into a range that looks like it fits.
    fn covers(&self, addr: u32, len: u32) -> bool {
        let start = crate::slice_address(&self.data) as u32;
        let size = (self.data.len() * core::mem::size_of::<u32>()) as u32;
        match addr.checked_sub(start) {
            Some(offset) => matches!(offset.checked_add(len), Some(end) if end <= size),
            None => false,
        }
    }

    /// Update an item on the stack to the given value
    fn update(&mut self, addr: u32, val: u32) {
        let a = addr as *mut u32;
        unsafe { *a = val };
    }

    /// Set the rsp value to the end of the stack
    fn set_rsp(&self, rsp: &mut u32) {
        *rsp = (crate::slice_address(&self.data) + self.data.len() * core::mem::size_of::<u32>())
            as u32;
    }

    /// Push a value onto the stack
    fn push(&mut self, rsp: &mut u32, val: u32) {
        *rsp = *rsp - core::mem::size_of::<u32>() as u32;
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
/// controller is left holding the tick in service, which stops the tick and everything else in
/// the timer's priority class until an unrelated device acknowledges the stale interrupt by
/// accident.
extern "C" fn end_of_interrupt() {
    crate::boot::x86::boot::finish_irq(super::TICK_IRQ);
}

/// The finishing function for irq handlers
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn irq_finisher(irqnum: u8) -> ! {
    naked_asm!(
        "\
        mov ebp, esp;\
        and esp, -16;\
        call {end_of_interrupt};\
        mov esp, ebp;\
        pop ebx;\
        pop eax;\
        pop ecx;\
        pop edx;\
        pop esi;\
        pop edi;\
        pop ebp;\
        iretd",
        end_of_interrupt = sym end_of_interrupt
    )
}
