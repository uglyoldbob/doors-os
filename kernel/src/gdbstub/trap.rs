//! The processor side of the gdbstub: what the trap handlers do while a debugger is attached, and
//! the state a stopped context leaves behind for it.
//!
//! # The model
//!
//! A debugger talks to one context at a time and expects that context to hold still while it is
//! examined. That is what this module arranges: the breakpoint trap handler stops the context that
//! took the trap *where it took it*, and keeps it there until the debugger says run again. The
//! register set the handler left on the stack is the authoritative picture of that context, so
//! [super::runner] reads and writes it directly instead of guessing at a saved stack frame.
//!
//! Stopping is only sound in some contexts, so the handlers check before they use it:
//!
//! * A context that holds a spin lock cannot be held. It is the only thing that can release the
//!   lock, and the debugger needs that same lock to answer the packets that follow, so holding it
//!   would wedge the session and the kernel with it.
//! * A context that is part way through an interrupt handler cannot be held either. Its
//!   acknowledgement at the interrupt controller is written at the end of the handler, so a handler
//!   that never finishes leaves the line in service, which on the local apic masks that vector
//!   class and everything at or below it - including, if the trap was in the scheduling tick, the
//!   tick that would have to run the debugger.
//! * The context the stub itself runs on cannot be held. Over tcp that is the async executor, which
//!   is also what pumps the network stack carrying the debug session, so stopping it stops the
//!   session; over serial it is the stub's own thread. [session_start] records whichever one that is.
//!
//! Where stopping is not sound the trap is still reported, but as a *snapshot*: the handler records
//! the register set, replaces the trap instruction with the one it displaced, and lets the context
//! run. The debugger is told the context stopped and reads exactly the registers it held at the
//! trap, but the context itself does not hold still, so anything it does next has already happened
//! by the time the debugger looks. That is the honest limit of debugging a kernel that carries its
//! debugger inside it, and it is reported as such by [single_step_is_honest].
//!
//! # Re-running a breakpoint
//!
//! A breakpoint is a `0xcc` written over the first byte of an instruction. Resuming a context that
//! is sitting on one would take the same trap again immediately, so releasing a context steps it
//! over its breakpoint instead: the displaced byte goes back, the trace flag is set, and the
//! resulting debug exception puts the trap instruction back ([step_over] and [debug] are the two
//! halves of that). For a debugger requested single step the same mechanism is used, except that
//! the debug exception that follows is reported as the completed step rather than swallowed.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering};

/// How many contexts can be held for the debugger at once.
///
/// Each one costs a register set, which is a few hundred bytes, and a session that stops more
/// contexts than this reports the rest as drops rather than waiting for room.
const SLOTS: usize = 4;

/// How many breakpoints can be installed at once.
const BREAKPOINTS: usize = 32;

/// The state of one stop slot.
///
/// A stopped context is either parked in its own trap handler (it cannot go anywhere until the
/// debugger releases it) or a snapshot the handler filled and left (the context carried on).
const SLOT_FREE: u8 = 0;
/// Parked, not yet reported to the debugger.
const SLOT_STOPPED: u8 = 1;
/// Parked and reported; the debugger has been told this is where it stopped.
const SLOT_PARKED_REPORTED: u8 = 2;
/// A snapshot that has not been reported.
const SLOT_SNAPSHOT: u8 = 3;
/// A snapshot that has been reported. Nothing is holding the context, so this exists only to keep
/// the registers readable until the debugger resumes.
const SLOT_SNAPSHOT_REPORTED: u8 = 4;

/// The reason a context stopped, as stored in a slot.
/// A trap instruction the debugger installed.
const REASON_SOFTWARE_BREAKPOINT: usize = 0;
/// A breakpoint the debugger asked for as a hardware one.
const REASON_HARDWARE_BREAKPOINT: usize = 1;
/// One instruction, as the debugger asked.
const REASON_STEP: usize = 2;

/// What stopped a context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// A trap instruction the debugger installed.
    SoftwareBreakpoint,
    /// A debug register breakpoint. The stub implements these by patching instructions, so a stop
    /// of this kind is reported for the request the debugger made, not for what the hardware saw.
    HardwareBreakpoint,
    /// A single instruction has been executed.
    Step,
}

/// A stop the debugger has not been told about yet.
#[derive(Debug, Clone, Copy)]
pub struct Stop {
    /// The scheduler task id of the context that stopped.
    pub tid: usize,
    /// What stopped it.
    pub reason: StopReason,
}

/// The register set a trap left on a context's stack.
///
/// The fields are in the order the trap entry leaves them, lowest address first, so the entry can
/// be a straight run of pushes and the epilogue a straight run of pops.
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct TrapFrame {
    /// r15 register, pushed last by the entry so it is the first field.
    pub r15: u64,
    /// r14 register.
    pub r14: u64,
    /// r13 register.
    pub r13: u64,
    /// r12 register.
    pub r12: u64,
    /// r11 register.
    pub r11: u64,
    /// r10 register.
    pub r10: u64,
    /// r9 register.
    pub r9: u64,
    /// r8 register.
    pub r8: u64,
    /// rbp register.
    pub rbp: u64,
    /// rdi register.
    pub rdi: u64,
    /// rsi register.
    pub rsi: u64,
    /// rdx register.
    pub rdx: u64,
    /// rcx register.
    pub rcx: u64,
    /// rbx register.
    pub rbx: u64,
    /// rax register.
    pub rax: u64,
    /// rip, the first word of the frame the processor pushed.
    pub rip: u64,
    /// Code segment the processor pushed.
    pub cs: u64,
    /// rflags the processor pushed.
    pub rflags: u64,
    /// Stack pointer the processor pushed. Only meaningful when the trap crossed privilege levels,
    /// which for a kernel means never; the debugger is given the pointer the entry started from.
    pub rsp: u64,
    /// Stack segment the processor pushed.
    pub ss: u64,
}

/// The register set a trap left on a context's stack.
#[cfg(target_arch = "x86")]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct TrapFrame {
    /// edi register. `pushal` pushes eax first and edi last, so edi is the field at the lowest
    /// address, which is where the entry points.
    pub edi: u32,
    /// esi register.
    pub esi: u32,
    /// ebp register.
    pub ebp: u32,
    /// esp as it was before the pushes. `popal` ignores this slot, which is also why a debugger
    /// writing it changes nothing the context resumes with.
    pub esp: u32,
    /// ebx register.
    pub ebx: u32,
    /// edx register.
    pub edx: u32,
    /// ecx register.
    pub ecx: u32,
    /// eax register, pushed first and therefore the last of the block.
    pub eax: u32,
    /// eip, the first word of the frame the processor pushed.
    pub eip: u32,
    /// Code segment the processor pushed.
    pub cs: u32,
    /// eflags the processor pushed. Nothing else of the frame follows it: a trap taken without a
    /// privilege change pushes eip, cs and eflags only.
    pub eflags: u32,
}

impl TrapFrame {
    /// The instruction pointer the context holds.
    pub fn pc(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        return self.rip as usize;
        #[cfg(target_arch = "x86")]
        return self.eip as usize;
    }

    /// Move where the context will resume.
    pub fn set_pc(&mut self, pc: usize) {
        #[cfg(target_arch = "x86_64")]
        {
            self.rip = pc as u64;
        }
        #[cfg(target_arch = "x86")]
        {
            self.eip = pc as u32;
        }
    }

    /// The stack pointer the context holds.
    pub fn sp(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        return self.rsp as usize;
        #[cfg(target_arch = "x86")]
        return self.esp as usize;
    }

    /// The processor flags the context holds.
    pub fn flags(&self) -> usize {
        #[cfg(target_arch = "x86_64")]
        return self.rflags as usize;
        #[cfg(target_arch = "x86")]
        return self.eflags as usize;
    }

    /// Set the processor flags the context will resume with.
    pub fn set_flags(&mut self, flags: usize) {
        #[cfg(target_arch = "x86_64")]
        {
            self.rflags = flags as u64;
        }
        #[cfg(target_arch = "x86")]
        {
            self.eflags = flags as u32;
        }
    }
}

/// The trap flag of rflags/eflags, which asks the processor for a debug exception after the next
/// instruction.
const TRACE_FLAG: usize = 1 << 8;

/// One debugger stop, parked or snapshotted.
struct Slot {
    /// One of the `SLOT_*` values. Written last when the slot is claimed and read first by whoever
    /// comes looking, so nothing else needs a lock.
    state: AtomicU8,
    /// The scheduler task id this stop belongs to.
    tid: AtomicUsize,
    /// One of the `REASON_*` values.
    reason: AtomicUsize,
    /// Where the register set lives. For a parked context this is the frame on its own stack, which
    /// stays exactly there while it is parked; for a snapshot it is [Slot::copy].
    frame: AtomicUsize,
    /// Storage for a snapshot's registers, which outlives the handler that took them.
    copy: FrameCell,
}

/// The snapshot half of a slot.
struct FrameCell(UnsafeCell<TrapFrame>);

// SAFETY: a slot's copy is written by the trap handler that claims the slot and read afterwards
// only by the stub, which cannot be running while that handler is (both are on one processor, and
// the state field is published with release ordering). There is never a second accessor to guard.
unsafe impl Sync for FrameCell {}

impl Slot {
    /// An unused slot.
    const fn new() -> Self {
        Self {
            state: AtomicU8::new(SLOT_FREE),
            tid: AtomicUsize::new(0),
            reason: AtomicUsize::new(0),
            frame: AtomicUsize::new(0),
            // SAFETY: [TrapFrame] is nothing but integer registers, and every bit pattern of one is
            // a valid (if meaningless) register set.
            copy: FrameCell(UnsafeCell::new(unsafe { core::mem::zeroed() })),
        }
    }

    /// Where the register set of this slot lives.
    ///
    /// A raw pointer rather than a borrow, because the slot only names the frame: for a parked slot it
    /// belongs to another context's stack, and handing out a `&mut` from a shared reference to the
    /// slot would claim otherwise.
    ///
    /// # Safety
    ///
    /// The slot must be occupied, and for a parked slot the context must still be parked: its frame is
    /// memory on that context's stack and stops being valid the moment it is released.
    unsafe fn frame(&self) -> *mut TrapFrame {
        self.frame.load(Ordering::Relaxed) as *mut TrapFrame
    }
}

/// The stops the debugger has been told about, or will be.
static SLOTS_ARRAY: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];

/// Whether a debugger session is live.
///
/// Without one there is nobody to release a stopped context, so a trap must never stop anything;
/// it is stepped over and carried on.
static CONNECTED: AtomicBool = AtomicBool::new(false);

/// The scheduler task id of the context the stub runs on, which must never be stopped.
///
/// 0 means "not recorded", and no task has that id.
static STUB_CONTEXT: AtomicUsize = AtomicUsize::new(0);

/// A breakpoint the debugger has installed.
struct Breakpoint {
    /// The address whose first byte has been replaced, or 0 when the entry is free.
    address: AtomicUsize,
    /// The byte that was there, and whether the debugger asked for a hardware breakpoint
    /// (bit 8). Written before the address, so an entry that can be found can be undone.
    info: AtomicUsize,
}

impl Breakpoint {
    /// An unused entry.
    const fn new() -> Self {
        Self {
            address: AtomicUsize::new(0),
            info: AtomicUsize::new(0),
        }
    }
}

/// Every instruction the debugger has had replaced by a trap.
static BREAKPOINT_TABLE: [Breakpoint; BREAKPOINTS] = [const { Breakpoint::new() }; BREAKPOINTS];

/// The byte written to make a trap instruction, cached from the machine description.
///
/// The debug exception handler has to put it back and cannot afford to lock anything to find it.
static TRAP_BYTE: AtomicUsize = AtomicUsize::new(0xcc);

/// A breakpoint instruction a context is stepping over, and whether the debug exception that
/// finishes the step belongs to the debugger.
struct StepOver {
    /// The address of the breakpoint being stepped over, or 0 when there is none.
    address: AtomicUsize,
    /// True when the debugger asked for this instruction to be stepped, so the debug exception
    /// that completes it is a stop to report rather than one to swallow.
    report: AtomicBool,
}

impl StepOver {
    /// An unused entry.
    const fn new() -> Self {
        Self {
            address: AtomicUsize::new(0),
            report: AtomicBool::new(false),
        }
    }
}

/// The breakpoints being stepped over right now, so [debug] can tell its own steps from anybody
/// else's.
static STEPPING: [StepOver; SLOTS] = [const { StepOver::new() }; SLOTS];

/// Number of traps that could not be recorded because every slot was full, for the debugger log to
/// read when a stop appears to have gone missing.
pub static DROPPED_STOPS: AtomicUsize = AtomicUsize::new(0);

/// The waker of the task servicing a session, published so that a trap can raise it.
///
/// A stub that is waiting for the kernel to stop cannot also be waiting for a byte from the debugger
/// with two separate awaits: parked in one, the other has no way to wake it. So the wait registers
/// this task with the trap module and lets a breakpoint raise it, which is what keeps the wait a
/// sleep rather than a poll.
///
/// It is an atomically published box rather than a locked cell because the caller is a trap handler:
/// a lock taken there could be held by a context the tick had already descheduled, and the handler
/// would spin for it forever. Exactly one waker is ever allocated, because the executor hands every
/// task the same one, so the box is written once and left.
static WAITER: AtomicPtr<core::task::Waker> = AtomicPtr::new(core::ptr::null_mut());

/// Whether a wake-up is already waiting for the stub, so a storm of traps raises it once.
static WAKE_RAISED: AtomicBool = AtomicBool::new(false);

/// Publish the waker of the task servicing the session, so [wake_stub] can reach it.
pub fn arm_stop_waker(waker: &core::task::Waker) {
    if WAITER.load(Ordering::Acquire).is_null() {
        let boxed = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(waker.clone()));
        // A second session arming at the same instant would leak its box rather than free one the
        // trap side may be reading, which is the lesser problem while there is one stub.
        match WAITER.compare_exchange(
            core::ptr::null_mut(),
            boxed,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(existing) => {
                drop(unsafe { alloc::boxed::Box::from_raw(boxed) });
                let _ = existing;
            }
        }
    }
}

/// Note that the stub has woken and is looking again, so the next trap may raise it afresh.
pub fn note_stub_awake() {
    WAKE_RAISED.store(false, Ordering::Release);
}

/// Raise the servicing task, if there is one and it is not already raised.
///
/// Called from the trap handler after a stop is recorded. Waking is what makes this safe to do from
/// there: the executor waker only pushes a task id into a lock free queue.
fn wake_stub() {
    let waiter = WAITER.load(Ordering::Acquire);
    if waiter.is_null() {
        return;
    }
    if WAKE_RAISED.swap(true, Ordering::AcqRel) {
        // Already raised; the stub will look at the slots when it runs.
        return;
    }
    // SAFETY: the pointer is only ever written once, from a null load, and never freed while it is
    // published. A waker may be cloned and woken from any context, which is all this does.
    unsafe { (*waiter).wake_by_ref() };
}

/// Number of breakpoint traps taken, whether or not they could be reported.
///
/// This exists to be read from the kernel log when a debugger complains that a breakpoint never
/// fired: a count that moves says the trap instruction is being reached, and the reason the session
/// did not hear about it is then one of the cases the module docs describe.
pub static BREAKPOINT_TRAPS: AtomicUsize = AtomicUsize::new(0);

/// Note that the trap instruction byte this machine uses, so the handlers can put it back without
/// asking the machine description (which needs a lock).
pub fn note_trap_byte(byte: u8) {
    TRAP_BYTE.store(byte as usize, Ordering::Relaxed);
}

/// A debugger session has started on this context.
///
/// Must be called from the context that services the session, because on a machine whose network
/// stack is driven by the async executor that context is the one thing the stub can never afford to
/// stop: parking it stops the connection the debugger is using.
pub fn session_start() {
    STUB_CONTEXT.store(crate::common::running_task_id(), Ordering::Relaxed);
    // A wake raised for a session that has since gone was never consumed, and leaving it set would
    // tell the next session's traps that the stub had already been raised.
    WAKE_RAISED.store(false, Ordering::Release);
    CONNECTED.store(true, Ordering::Release);
}

/// A debugger session has ended, so everything it was holding must go.
///
/// Called when the last session closes, whether the debugger detached, hung up or lost the
/// connection. A parked context whose debugger has gone would otherwise sit in its trap handler for
/// the rest of the boot.
pub fn session_end() {
    CONNECTED.store(false, Ordering::Release);
    // The text goes back first, so a context released below resumes onto a real instruction rather
    // than taking a trap nobody is coming to service. Resuming at the breakpoint address is what a
    // debugger means by detaching: the instruction the debugger stopped on is then executed.
    restore_breakpoints();
    release_all();
    STUB_CONTEXT.store(0, Ordering::Relaxed);
}

/// Install a trap instruction at `address`, remembering what was displaced.
///
/// Returns false when the table is full.
pub fn insert_breakpoint(address: usize, hardware: bool) -> bool {
    if bp_lookup(address).is_some() {
        // Already installed. Gdb is not supposed to insert the same address twice, and treating a
        // duplicate as success keeps the existing entry (and the byte it remembers) intact.
        return true;
    }
    let byte = TRAP_BYTE.load(Ordering::Relaxed) as u8;
    let displaced = volatile_read(address);
    for b in &BREAKPOINT_TABLE {
        if b.address.load(Ordering::Relaxed) == 0 {
            // The byte goes back out in the same order: info first, address last. A handler that
            // finds an address can therefore always find the byte it needs with it.
            b.info.store(
                displaced as usize | if hardware { 1 << 8 } else { 0 },
                Ordering::Relaxed,
            );
            volatile_write(address, byte);
            b.address.store(address, Ordering::Release);
            return true;
        }
    }
    false
}

/// Put the instruction back and forget the breakpoint at `address`.
///
/// Returns false when no breakpoint is installed there.
pub fn remove_breakpoint(address: usize) -> bool {
    for b in &BREAKPOINT_TABLE {
        if b.address.load(Ordering::Acquire) == address {
            // Clear the address first. A trap that arrives between these two steps then finds no
            // breakpoint and falls to whatever else owns the instruction, rather than to an entry
            // that has been promised to someone else.
            b.address.store(0, Ordering::Release);
            let info = b.info.load(Ordering::Relaxed);
            b.info.store(0, Ordering::Relaxed);
            volatile_write(address, info as u8);
            // A step over this breakpoint may already be in flight. It is left alone: when the debug
            // exception lands it finds no breakpoint to put back, so the instruction simply runs and
            // the entry retires.
            return true;
        }
    }
    false
}

/// Put back every instruction the debugger has had patched.
pub fn restore_breakpoints() {
    for b in &BREAKPOINT_TABLE {
        let address = b.address.load(Ordering::Relaxed);
        if address != 0 {
            let info = b.info.load(Ordering::Relaxed);
            b.address.store(0, Ordering::Relaxed);
            b.info.store(0, Ordering::Relaxed);
            volatile_write(address, info as u8);
        }
    }
}

/// The displaced instruction byte of the breakpoint at `address`, and whether it was asked for as a
/// hardware breakpoint.
fn bp_lookup(address: usize) -> Option<(u8, bool)> {
    for b in &BREAKPOINT_TABLE {
        if b.address.load(Ordering::Acquire) == address {
            let info = b.info.load(Ordering::Relaxed);
            return Some((info as u8, (info & (1 << 8)) != 0));
        }
    }
    None
}

/// Stop a debugger holding this context.
fn parkable(tid: usize) -> bool {
    // A context holding a spin lock, or inside an interrupt handler with an acknowledgement
    // outstanding, or carrying the debug session itself, must not be held. See the module docs.
    crate::common::preempt_get() == 0
        && crate::common::irq_depth() == 0
        && tid != 0
        && tid != STUB_CONTEXT.load(Ordering::Relaxed)
}

/// Whether this context is stopped for the debugger right now.
pub fn is_stopped(tid: usize) -> bool {
    SLOTS_ARRAY.iter().any(|s| {
        s.state.load(Ordering::Acquire) != SLOT_FREE && s.tid.load(Ordering::Relaxed) == tid
    })
}

/// Report the tid of every context currently stopped for the debugger.
///
/// These are the contexts whose registers the stub can state exactly, and a stopped context is not
/// always findable through the scheduler: while it is the running one its saved context has been
/// taken by the switch that brought it back, so the stub has to be able to name it on its own.
pub fn stopped_tids(visit: &mut dyn FnMut(usize)) {
    for slot in &SLOTS_ARRAY {
        if slot.state.load(Ordering::Acquire) == SLOT_FREE {
            continue;
        }
        visit(slot.tid.load(Ordering::Relaxed));
    }
}

/// Claim an empty slot and fill it in.
///
/// Returns the slot, in the given state, or [None] when every slot is taken (in which case the
/// caller must let the context run rather than wait for room).
fn claim(state: u8, tid: usize, reason: StopReason, frame: &TrapFrame) -> Option<&'static Slot> {
    for slot in &SLOTS_ARRAY {
        if slot
            .state
            .compare_exchange(SLOT_FREE, state, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        slot.tid.store(tid, Ordering::Relaxed);
        slot.reason.store(
            match reason {
                StopReason::SoftwareBreakpoint => REASON_SOFTWARE_BREAKPOINT,
                StopReason::HardwareBreakpoint => REASON_HARDWARE_BREAKPOINT,
                StopReason::Step => REASON_STEP,
            },
            Ordering::Relaxed,
        );
        // A parked slot names the caller's frame, which stays exactly where it is while the context
        // is parked in the handler that made it. A snapshot cannot: that context is about to carry
        // on and reuse the stack, so its registers are copied into the slot and the slot names the
        // copy.
        slot.frame.store(
            if state == SLOT_SNAPSHOT {
                unsafe {
                    *slot.copy.0.get() = *frame;
                    crate::address(&*slot.copy.0.get())
                }
            } else {
                crate::address(frame)
            },
            Ordering::Relaxed,
        );
        // The stub cannot find out by looking; it has to be told.
        wake_stub();
        return Some(slot);
    }
    DROPPED_STOPS.fetch_add(1, Ordering::Relaxed);
    None
}

/// The reason code recorded in a slot, as the type the stub reports.
fn reason_of(slot: &Slot) -> StopReason {
    match slot.reason.load(Ordering::Relaxed) {
        REASON_HARDWARE_BREAKPOINT => StopReason::HardwareBreakpoint,
        REASON_STEP => StopReason::Step,
        _ => StopReason::SoftwareBreakpoint,
    }
}

/// The next stop the debugger has not been told about, marking it reported.
///
/// Called by the stub, from the loop that services a running target. Stops recorded while the
/// debugger was busy looking at an earlier one are kept, and come out here in order.
pub fn next_stop() -> Option<Stop> {
    for slot in &SLOTS_ARRAY {
        let state = slot.state.load(Ordering::Acquire);
        let reported = if state == SLOT_STOPPED {
            SLOT_PARKED_REPORTED
        } else if state == SLOT_SNAPSHOT {
            SLOT_SNAPSHOT_REPORTED
        } else {
            continue;
        };
        if slot
            .state
            .compare_exchange(state, reported, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        return Some(Stop {
            tid: slot.tid.load(Ordering::Relaxed),
            reason: reason_of(slot),
        });
    }
    None
}

/// Whether this context is stopped for the debugger right now.
/// The register set of the context the debugger has stopped, if it has one for that task.
///
/// This is the authoritative picture while a context is stopped: the frame its trap handler left,
/// which is what the epilogue will restore, rather than the guess the scheduler's saved stack
/// pointer supports.
pub fn frame_of(tid: usize) -> Option<&'static mut TrapFrame> {
    for slot in &SLOTS_ARRAY {
        if slot.state.load(Ordering::Acquire) == SLOT_FREE {
            continue;
        }
        if slot.tid.load(Ordering::Relaxed) == tid {
            // SAFETY: the slot is occupied, so the frame it names belongs to this stop. A parked
            // context cannot have moved on, because it is parked; the snapshot copy is owned by the
            // slot. The stub is the only caller, and it does not hold on to what it gets here across
            // a release.
            return Some(unsafe { &mut *slot.frame() });
        }
    }
    None
}

/// Resume every context the debugger has released.
///
/// `step` names a task the debugger asked to execute exactly one instruction, which only means
/// anything for a context this stub is actually holding (see [single_step_is_honest]). Each context
/// that is sitting on a breakpoint is stepped over it, because resuming it onto the trap instruction
/// would take the same trap again before the debugger saw anything.
///
/// Returns false if a step was asked for a context that is not held.
pub fn resume(step: Option<usize>) -> bool {
    let mut step_ok = true;
    if let Some(tid) = step {
        if !SLOTS_ARRAY.iter().any(|s| {
            s.state.load(Ordering::Acquire) == SLOT_PARKED_REPORTED
                && s.tid.load(Ordering::Relaxed) == tid
        }) {
            step_ok = false;
        }
    }
    for slot in &SLOTS_ARRAY {
        if slot.state.load(Ordering::Acquire) != SLOT_PARKED_REPORTED {
            continue;
        }
        let tid = slot.tid.load(Ordering::Relaxed);
        // SAFETY: the slot is occupied and the context it belongs to is parked in its own trap
        // handler, so nothing else is using this frame. It stops being valid the instant the state
        // goes free, which is why every write happens before the store below.
        let frame = unsafe { &mut *slot.frame() };
        let pc = frame.pc();
        if bp_lookup(pc).is_some() {
            step_over(frame, pc, step == Some(tid));
        } else if step == Some(tid) {
            frame.set_flags(frame.flags() | TRACE_FLAG);
        }
        slot.state.store(SLOT_FREE, Ordering::Release);
    }
    // Anything that was only a snapshot has nothing to release. Drop it so a later stop can use the
    // slot - unless the step could not be carried out, in which case the debugger is about to be told
    // that this is where the context stopped, and it is still reading those registers when it asks.
    if step_ok {
        for slot in &SLOTS_ARRAY {
            if slot.state.load(Ordering::Acquire) == SLOT_SNAPSHOT_REPORTED {
                slot.state.store(SLOT_FREE, Ordering::Release);
            }
        }
    }
    step_ok
}

/// Let go of everything the debugger was holding.
///
/// Used when a session ends. The frames are left exactly as they are, which is what the debugger
/// means when it detaches from a stopped program: whatever it wrote to the registers is what the
/// context resumes with.
fn release_all() {
    for slot in &SLOTS_ARRAY {
        if slot.state.load(Ordering::Acquire) == SLOT_FREE {
            continue;
        }
        slot.state.store(SLOT_FREE, Ordering::Release);
    }
    for s in &STEPPING {
        s.address.store(0, Ordering::Relaxed);
    }
}

/// Set a context up to execute the instruction under its breakpoint without trapping on it.
///
/// The displaced byte goes back and the trace flag is raised; [debug] puts the trap instruction in
/// again when the step lands.
fn step_over(frame: &mut TrapFrame, address: usize, report: bool) {
    let Some((original, _)) = bp_lookup(address) else {
        return;
    };
    volatile_write(address, original);
    for s in &STEPPING {
        if s.address.load(Ordering::Relaxed) == 0 {
            s.report.store(report, Ordering::Relaxed);
            s.address.store(address, Ordering::Release);
            break;
        }
    }
    frame.set_flags(frame.flags() | TRACE_FLAG);
}

/// The trap instruction is under the context's instruction pointer, and the debugger is not going to
/// be told: put the real instruction back and step past it.
fn slip_past(frame: &mut TrapFrame, address: usize) {
    step_over(frame, address, false);
}

/// Handle a breakpoint trap. Returns true when the trap belonged to the debugger.
///
/// # Safety
///
/// `frame` must be the frame the trap entry is about to restore, and this must be called from the
/// trap entry itself (see `crate::boot::x86`), because stopping a context means not returning from
/// here.
pub unsafe fn breakpoint(frame: &mut TrapFrame) -> bool {
    // The processor pushes the address *after* the trap instruction, and the debugger wants the
    // address of the instruction it stopped on.
    let pc = frame.pc();
    if pc == 0 {
        return false;
    }
    let address = pc - 1;
    let Some((_, hardware)) = bp_lookup(address) else {
        return false;
    };
    frame.set_pc(address);
    BREAKPOINT_TRAPS.fetch_add(1, Ordering::Relaxed);
    let reason = if hardware {
        StopReason::HardwareBreakpoint
    } else {
        StopReason::SoftwareBreakpoint
    };
    if !CONNECTED.load(Ordering::Acquire) {
        // No session to report to, and nobody who would ever release a stopped context.
        slip_past(frame, address);
        return true;
    }
    let tid = crate::common::running_task_id();
    if parkable(tid) {
        if let Some(slot) = claim(SLOT_STOPPED, tid, reason, frame) {
            park(slot);
            return true;
        }
    } else {
        claim(SLOT_SNAPSHOT, tid, reason, frame);
    }
    // Either this context could not be held, or there was no room to record it. Run the displaced
    // instruction rather than skipping it.
    slip_past(frame, address);
    true
}

/// Handle a debug exception. Returns true when it belonged to the debugger.
///
/// # Safety
///
/// As for [breakpoint].
pub unsafe fn debug(frame: &mut TrapFrame) -> bool {
    let pc = frame.pc();
    // The trace flag is raised in the frame this handler returns to, and the processor leaves it set
    // there - so a debug exception that has been dealt with has to take it back out, or the context
    // steps every instruction from here on. That is true whether or not the step is reported: the flag
    // asked for one boundary, and it has had it.
    frame.set_flags(frame.flags() & !TRACE_FLAG);
    // Is this the step that carries a context past a breakpoint instruction?
    for s in &STEPPING {
        let address = s.address.load(Ordering::Acquire);
        if address == 0 {
            continue;
        }
        // The trace exception lands on the next instruction boundary, so the address being stepped
        // over is somewhere in the instruction just executed.
        if pc > address && (pc - address) <= 15 {
            s.address.store(0, Ordering::Relaxed);
            let report = s.report.load(Ordering::Relaxed);
            // The trap instruction goes back, so the breakpoint still works next time round.
            if bp_lookup(address).is_some() {
                volatile_write(address, TRAP_BYTE.load(Ordering::Relaxed) as u8);
            }
            // A step this stub asked for on the way to a real resume belongs to nobody; the
            // debugger carries on waiting for whatever stop it asked for next.
            return if report { stop_step(frame) } else { true };
        }
    }
    // Anything else that arrives here with a session live is the completion of a single step the
    // debugger asked for. With no session there is nothing to stop for, and the exception is not
    // ours.
    if !CONNECTED.load(Ordering::Acquire) {
        return false;
    }
    stop_step(frame)
}

/// Stop for a completed step, holding the context if that is sound.
///
/// Returns false only when there is no session left to stop for.
unsafe fn stop_step(frame: &mut TrapFrame) -> bool {
    if !CONNECTED.load(Ordering::Acquire) {
        return false;
    }
    let tid = crate::common::running_task_id();
    if parkable(tid) {
        // No room to record it is not a reason to lose the step; let the context carry on.
        if let Some(slot) = claim(SLOT_STOPPED, tid, StopReason::Step, frame) {
            park(slot);
        }
    } else {
        claim(SLOT_SNAPSHOT, tid, StopReason::Step, frame);
    }
    true
}

/// Hold a stopped context until the debugger releases it.
///
/// The kernel is not frozen around it: yielding with interrupts enabled lets the scheduling tick
/// switch this context out, which is what gives the rest of the kernel - the executor carrying the
/// debug session, above all - the processor it needs to answer the debugger.
fn park(slot: &Slot) {
    loop {
        if slot.state.load(Ordering::Acquire) == SLOT_FREE {
            return;
        }
        crate::scheduler::yield_task();
        // Let the tick land. `yield_task` asks the timer for one, and the switch itself happens
        // when the interrupt is delivered, which needs the interrupt flag open.
        enable_interrupts_and_wait(slot);
    }
}

/// Open the interrupt flag and stop until something happens.
///
/// Returning here means either the tick arrived and switched this context out (it comes back to the
/// top of the park loop) or another interrupt did, which is equally fine.
fn enable_interrupts_and_wait(slot: &Slot) {
    if slot.state.load(Ordering::Acquire) == SLOT_FREE {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    x86_64::instructions::interrupts::enable_and_hlt();
    #[cfg(target_arch = "x86")]
    unsafe {
        // SAFETY: re-enabling interrupts while a context is deliberately held for a debugger is the
        // whole mechanism; the tick is what runs the rest of the kernel meanwhile.
        x86::irq::enable();
        x86::halt();
    }
}

/// Whether the debugger can be promised real single-stepping for the context it is talking to.
///
/// False means the context is running free and only snapshots of it are available, so a step cannot
/// be carried out.
pub fn single_step_is_honest(tid: usize) -> bool {
    SLOTS_ARRAY.iter().any(|s| {
        s.state.load(Ordering::Acquire) == SLOT_PARKED_REPORTED
            && s.tid.load(Ordering::Relaxed) == tid
    })
}

/// Read a byte of kernel memory without the compiler deciding it never changes.
///
/// Breakpoint patching writes through a raw pointer to text the compiler has no model for, so every
/// read that has to see the result of such a write goes through here too.
fn volatile_read(address: usize) -> u8 {
    unsafe { (address as *const u8).read_volatile() }
}

/// Write a byte of kernel memory without the compiler deciding the old value is still there.
fn volatile_write(address: usize, value: u8) {
    unsafe { (address as *mut u8).write_volatile(value) };
}
