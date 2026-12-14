//! The gdbstub target itself and the loops used to run it.
//!
//! This is only compiled when the kernel configuration enables the gdbstub. The
//! architecture definitions the stub is built on top of live in the sibling
//! [`x86`](super::x86) module, which is always compiled because the scheduler
//! relies on the register layouts it defines.
//!
//! # Running the kernel
//!
//! A debugger expects to be able to say run, and to be told when something stopped it. That is the
//! job of the [`trap`](super::trap) module: a breakpoint trap holds the context that took it, and the
//! loops here collect what it left behind and report it. The three entry points below differ only in
//! how they reach the debugger - a polled serial port, the same port as a stream, or the kernel's own
//! tcp stack - so all three drive the same state machine and all three answer a `Running` stub the
//! same way: look for a stop, look for a byte from the debugger, then let the kernel have the
//! processor.

use core::num::NonZero;

use gdbstub::{
    stub::MultiThreadStopReason,
    target::{
        ext::base::multithread::{MultiThreadBase, MultiThreadResume, MultiThreadSingleStep},
        TargetError,
    },
};

use crate::{
    kernel::OwnedDevice,
    modules::serial::{Serial, SerialTrait},
};

use super::trap;

/// The value stored in [PEEKED] when nothing is buffered in it.
const NOTHING_PEEKED: u32 = u32::MAX;

/// One byte buffered so that a peek at the serial connection does not consume it.
///
/// The serial port can only be read, not looked at, and [gdbstub::conn::ConnectionExt::peek] promises
/// a look. One slot is enough because there is one serial stub and it never looks more than one byte
/// ahead of itself.
static PEEKED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(NOTHING_PEEKED);

/// A target for the gdbstub
struct DoorsTarget {
    /// The thread the debugger last asked to execute a single instruction.
    ///
    /// Resume actions arrive one at a time and are only carried out when the stub says run, which is
    /// when [MultiThreadResume::resume] happens, so the request has to wait here until then.
    step: Option<NonZero<usize>>,
    /// A step the debugger asked for that this stub cannot carry out, because the context it names is
    /// not one it is holding.
    ///
    /// The session is kept alive and the step reported as finished rather than refused, because a
    /// debugger asks for this on its own initiative: when it is stopped on a breakpoint and told to
    /// continue, it first removes that breakpoint and asks for a single step past it, which is a
    /// request about the debugger's bookkeeping rather than about the running kernel.
    unheld_step: Option<NonZero<usize>>,
}

impl DoorsTarget {
    /// Construct a new self
    pub fn new() -> Self {
        Self {
            step: None,
            unheld_step: None,
        }
    }

    /// Take a step that was asked for but could not be carried out, once.
    fn take_unheld_step(&mut self) -> Option<NonZero<usize>> {
        self.unheld_step.take()
    }
}

impl Drop for DoorsTarget {
    fn drop(&mut self) {
        // Nothing can be left patched for a debugger that is no longer there, and no context can be
        // left held by one.
        trap::session_end();
    }
}

#[cfg(target_arch = "x86_64")]
impl gdbstub::target::Target for DoorsTarget {
    type Arch = super::x86::X86_64_SSE;
    type Error = alloc::string::String;

    fn base_ops(&mut self) -> gdbstub::target::ext::base::BaseOps<'_, Self::Arch, Self::Error> {
        gdbstub::target::ext::base::BaseOps::MultiThread(self)
    }

    fn support_breakpoints(
        &mut self,
    ) -> Option<gdbstub::target::ext::breakpoints::BreakpointsOps<'_, Self>> {
        Some(self)
    }
}

#[cfg(target_arch = "x86")]
impl gdbstub::target::Target for DoorsTarget {
    type Arch = super::x86::X86_SSE;
    type Error = alloc::string::String;

    fn base_ops(&mut self) -> gdbstub::target::ext::base::BaseOps<'_, Self::Arch, Self::Error> {
        gdbstub::target::ext::base::BaseOps::MultiThread(self)
    }

    // This used to declare breakpoints unsupported and let the debugger write the trap instruction
    // itself with a plain memory write instead. That cannot work: a breakpoint this stub does not
    // know about has no record of the instruction it displaced, so the trap it takes cannot be
    // undone and the debugger is never told where it stopped.
    fn support_breakpoints(
        &mut self,
    ) -> Option<gdbstub::target::ext::breakpoints::BreakpointsOps<'_, Self>> {
        Some(self)
    }
}

impl gdbstub::target::ext::breakpoints::Breakpoints for DoorsTarget {
    fn support_hw_breakpoint(
        &mut self,
    ) -> Option<gdbstub::target::ext::breakpoints::HwBreakpointOps<'_, Self>> {
        Some(self)
    }

    fn support_hw_watchpoint(
        &mut self,
    ) -> Option<gdbstub::target::ext::breakpoints::HwWatchpointOps<'_, Self>> {
        None
    }

    fn support_sw_breakpoint(
        &mut self,
    ) -> Option<gdbstub::target::ext::breakpoints::SwBreakpointOps<'_, Self>> {
        Some(self)
    }
}

impl gdbstub::target::ext::breakpoints::SwBreakpoint for DoorsTarget {
    fn add_sw_breakpoint(
        &mut self,
        addr: <Self::Arch as gdbstub::arch::Arch>::Usize,
        _kind: <Self::Arch as gdbstub::arch::Arch>::BreakpointKind,
    ) -> gdbstub::target::TargetResult<bool, Self> {
        self.patch(addr as usize, false)
    }

    fn remove_sw_breakpoint(
        &mut self,
        addr: <Self::Arch as gdbstub::arch::Arch>::Usize,
        _kind: <Self::Arch as gdbstub::arch::Arch>::BreakpointKind,
    ) -> gdbstub::target::TargetResult<bool, Self> {
        Ok(trap::remove_breakpoint(addr as usize))
    }
}

impl gdbstub::target::ext::breakpoints::HwBreakpoint for DoorsTarget {
    // A hardware breakpoint is carried out by patching an instruction rather than by programming a
    // debug register. The debug registers belong to whichever context is running and this kernel does
    // not save them across a switch, so a breakpoint set while one task ran would fire for whatever
    // runs next. Stopping the context is what the debugger is really asking for, and this does that.
    fn add_hw_breakpoint(
        &mut self,
        addr: <Self::Arch as gdbstub::arch::Arch>::Usize,
        _kind: <Self::Arch as gdbstub::arch::Arch>::BreakpointKind,
    ) -> gdbstub::target::TargetResult<bool, Self> {
        self.patch(addr as usize, true)
    }

    fn remove_hw_breakpoint(
        &mut self,
        addr: <Self::Arch as gdbstub::arch::Arch>::Usize,
        _kind: <Self::Arch as gdbstub::arch::Arch>::BreakpointKind,
    ) -> gdbstub::target::TargetResult<bool, Self> {
        Ok(trap::remove_breakpoint(addr as usize))
    }
}

impl DoorsTarget {
    /// Patch an instruction into a trap, remembering what went away.
    fn patch(
        &mut self,
        addr: usize,
        hardware: bool,
    ) -> gdbstub::target::TargetResult<bool, DoorsTarget> {
        use crate::kernel::SystemTrait;
        // The trap byte is cached in the trap module because the debug exception has to put one back
        // while holding nothing that could be locked.
        if let Some(byte) = crate::SYSTEM.read().breakpoint() {
            trap::note_trap_byte(byte);
        }
        Ok(trap::insert_breakpoint(addr, hardware))
    }
}

impl MultiThreadResume for DoorsTarget {
    fn resume(&mut self) -> Result<(), Self::Error> {
        // Everything the debugger asked for since [Self::clear_resume_actions] is carried out here:
        // the contexts being held are let go, each one stepped past the breakpoint it is sitting on so
        // that it cannot take the same trap again on its way out.
        let step = self.step.take().map(|t| t.get());
        crate::VGA.print_str(&alloc::format!(
            "The gdbstub resumes the kernel, stepping {:?}, {} breakpoint traps so far\r\n",
            step,
            trap::BREAKPOINT_TRAPS.load(core::sync::atomic::Ordering::Relaxed)
        ));
        if !trap::resume(step) {
            // Nothing is held still enough to be stepped. The resume still stands - the kernel is
            // running, which is the other half of what was asked for - and the step is reported as it
            // comes out of the wait below. The log says so plainly, because a debugger that is handed
            // a completed step has otherwise no hint that no instruction was executed.
            crate::VGA.print_str(
                "The gdbstub is not holding that context, so the step cannot be carried out\r\n",
            );
            self.unheld_step = step.and_then(NonZero::new);
        }
        Ok(())
    }

    fn clear_resume_actions(&mut self) -> Result<(), Self::Error> {
        self.step = None;
        Ok(())
    }

    fn set_resume_action_continue(
        &mut self,
        _tid: gdbstub::common::Tid,
        _signal: Option<gdbstub::common::Signal>,
    ) -> Result<(), Self::Error> {
        // Continuing is the default: every context the stub holds is released and the kernel runs
        // until the next trap.
        Ok(())
    }

    fn support_single_step(
        &mut self,
    ) -> Option<gdbstub::target::ext::base::multithread::MultiThreadSingleStepOps<'_, Self>> {
        Some(self)
    }
}

impl MultiThreadSingleStep for DoorsTarget {
    fn set_resume_action_step(
        &mut self,
        tid: gdbstub::common::Tid,
        _signal: Option<gdbstub::common::Signal>,
    ) -> Result<(), Self::Error> {
        self.step = Some(tid);
        Ok(())
    }
}

impl MultiThreadBase for DoorsTarget {
    fn is_thread_alive(&mut self, tid: gdbstub::common::Tid) -> Result<bool, Self::Error> {
        if trap::is_stopped(tid.get()) {
            return Ok(true);
        }
        let s = crate::scheduler::SCHEDULER.read();
        let s = s.as_ref().unwrap().sync_access();
        let task = s.lookup_all(tid.into());
        Ok(task.is_some())
    }

    fn list_active_threads(
        &mut self,
        thread_is_active: &mut dyn FnMut(gdbstub::common::Tid),
    ) -> Result<(), Self::Error> {
        // Everything the stub is holding goes first. A stopped context is named by the stop reason it
        // reports, so it has to be in the list the debugger was given, and it cannot always be found
        // through the scheduler: while it happens to be the running task its saved context has been
        // taken by the switch that restored it.
        let mut stopped = alloc::vec::Vec::new();
        trap::stopped_tids(&mut |tid| {
            if let Some(tid) = NonZero::new(tid) {
                stopped.push(tid);
                thread_is_active(tid);
            }
        });
        let s = crate::scheduler::SCHEDULER.read();
        let s = s.as_ref().unwrap().sync_access();
        for (taskid, _task) in s.iter() {
            // The running task is deliberately not in this list (the tick swaps it with the one it
            // switches to), and unlike the stopped contexts above there is nothing to say where it is,
            // because a running context has no saved registers: they are in the processor. It is only
            // named to the debugger once something stops it.
            if let Some(tid) = NonZero::new(taskid.value()) {
                if !stopped.contains(&tid) {
                    thread_is_active(tid);
                }
            }
        }
        Ok(())
    }

    fn support_resume(
        &mut self,
    ) -> Option<gdbstub::target::ext::base::multithread::MultiThreadResumeOps<'_, Self>> {
        Some(self)
    }

    fn support_single_register_access(
        &mut self,
    ) -> Option<
        gdbstub::target::ext::base::single_register_access::SingleRegisterAccessOps<
            '_,
            gdbstub::common::Tid,
            Self,
        >,
    > {
        None
    }

    fn support_thread_extra_info(
        &mut self,
    ) -> Option<gdbstub::target::ext::thread_extra_info::ThreadExtraInfoOps<'_, Self>> {
        Some(self)
    }

    #[cfg(target_arch = "x86_64")]
    fn read_registers(
        &mut self,
        regs: &mut <Self::Arch as gdbstub::arch::Arch>::Registers,
        tid: gdbstub::common::Tid,
    ) -> gdbstub::target::TargetResult<(), Self> {
        // A context the stub is holding has its registers exactly where the trap left them, which is
        // the only honest answer available for it: this is the frame the trap epilogue restores from.
        if let Some(frame) = trap::frame_of(tid.get()) {
            regs.regs[0] = frame.rax;
            regs.regs[1] = frame.rbx;
            regs.regs[2] = frame.rcx;
            regs.regs[3] = frame.rdx;
            regs.regs[4] = frame.rsi;
            regs.regs[5] = frame.rdi;
            regs.regs[6] = frame.rbp;
            regs.regs[7] = frame.rsp;
            regs.regs[8] = frame.r8;
            regs.regs[9] = frame.r9;
            regs.regs[10] = frame.r10;
            regs.regs[11] = frame.r11;
            regs.regs[12] = frame.r12;
            regs.regs[13] = frame.r13;
            regs.regs[14] = frame.r14;
            regs.regs[15] = frame.r15;
            regs.rip = frame.rip;
            regs.eflags = frame.rflags as u32;
            regs.segments.cs = frame.cs as u32;
            regs.segments.ss = frame.ss as u32;
            regs.segments.ds = 16;
            regs.segments.es = 16;
            regs.segments.fs = 16;
            regs.segments.gs = 16;
            return Ok(());
        }
        let s = crate::scheduler::SCHEDULER.read();
        let s = s.as_ref().unwrap().sync_access();
        let task = s.lookup_all(tid.into());
        if let Some((_taskid, task)) = task {
            if let Some((context, scontext)) = task.examine_stack() {
                regs.eflags = (scontext.rflags & 0xFFFFFFFF) as u32;
                regs.segments.cs = 8;
                regs.segments.ds = 16;
                regs.segments.es = 16;
                regs.segments.fs = 16;
                regs.segments.gs = 16;
                regs.segments.ss = 16;
                regs.regs[0] = scontext.rax;
                regs.regs[1] = scontext.rbx;
                regs.regs[2] = scontext.rcx;
                regs.regs[3] = scontext.rdx;
                regs.regs[4] = scontext.rsi;
                regs.regs[5] = scontext.rdi;
                regs.regs[6] = scontext.rbp;
                regs.regs[7] = context.rsp;
                regs.regs[8] = scontext.r8;
                regs.regs[9] = scontext.r9;
                regs.regs[10] = scontext.r10;
                regs.regs[11] = scontext.r11;
                regs.regs[12] = scontext.r12;
                regs.regs[13] = context.r13;
                regs.regs[14] = scontext.r14;
                regs.regs[15] = scontext.r15;
                regs.rip = scontext.rip;
                Ok(())
            } else {
                Err(gdbstub::target::TargetError::Errno(42))
            }
        } else {
            Err(gdbstub::target::TargetError::Errno(43))
        }
    }

    #[cfg(target_arch = "x86")]
    fn read_registers(
        &mut self,
        regs: &mut <Self::Arch as gdbstub::arch::Arch>::Registers,
        tid: gdbstub::common::Tid,
    ) -> gdbstub::target::TargetResult<(), Self> {
        if let Some(frame) = trap::frame_of(tid.get()) {
            regs.eax = frame.eax;
            regs.ecx = frame.ecx;
            regs.edx = frame.edx;
            regs.ebx = frame.ebx;
            regs.esp = frame.esp;
            regs.ebp = frame.ebp;
            regs.esi = frame.esi;
            regs.edi = frame.edi;
            regs.eip = frame.eip;
            regs.eflags = frame.eflags;
            regs.segments.cs = frame.cs as u32;
            regs.segments.ss = 16;
            regs.segments.ds = 8;
            regs.segments.es = 8;
            regs.segments.fs = 8;
            regs.segments.gs = 8;
            return Ok(());
        }
        let s = crate::scheduler::SCHEDULER.read();
        let s = s.as_ref().unwrap().sync_access();
        let task = s.lookup_all(tid.into());
        if let Some((_taskid, task)) = task {
            if let Some((context, scontext)) = task.examine_stack() {
                regs.eflags = scontext.eflags;
                regs.segments.cs = 8;
                regs.segments.ds = 8;
                regs.segments.es = 8;
                regs.segments.fs = 8;
                regs.segments.gs = 8;
                regs.segments.ss = 16;
                regs.eax = scontext.eax;
                regs.ebx = scontext.ebx;
                regs.ecx = scontext.ecx;
                regs.edx = scontext.edx;
                regs.esi = scontext.esi;
                regs.edi = scontext.edi;
                regs.ebp = scontext.ebp;
                regs.esp = context.esp;
                regs.eip = scontext.eip;
                Ok(())
            } else {
                Err(gdbstub::target::TargetError::Errno(42))
            }
        } else {
            Err(gdbstub::target::TargetError::Errno(43))
        }
    }

    fn write_registers(
        &mut self,
        regs: &<Self::Arch as gdbstub::arch::Arch>::Registers,
        tid: gdbstub::common::Tid,
    ) -> gdbstub::target::TargetResult<(), Self> {
        // Written back into the frame the trap entry restores from, so what the debugger sets is what
        // the context resumes with.
        #[cfg(target_arch = "x86_64")]
        if let Some(frame) = trap::frame_of(tid.get()) {
            frame.rax = regs.regs[0];
            frame.rbx = regs.regs[1];
            frame.rcx = regs.regs[2];
            frame.rdx = regs.regs[3];
            frame.rsi = regs.regs[4];
            frame.rdi = regs.regs[5];
            frame.rbp = regs.regs[6];
            frame.rsp = regs.regs[7];
            frame.r8 = regs.regs[8];
            frame.r9 = regs.regs[9];
            frame.r10 = regs.regs[10];
            frame.r11 = regs.regs[11];
            frame.r12 = regs.regs[12];
            frame.r13 = regs.regs[13];
            frame.r14 = regs.regs[14];
            frame.r15 = regs.regs[15];
            frame.rip = regs.rip;
            frame.rflags = regs.eflags as u64;
            return Ok(());
        }
        #[cfg(target_arch = "x86")]
        if let Some(frame) = trap::frame_of(tid.get()) {
            frame.eax = regs.eax;
            frame.ecx = regs.ecx;
            frame.edx = regs.edx;
            frame.ebx = regs.ebx;
            frame.esi = regs.esi;
            frame.edi = regs.edi;
            frame.ebp = regs.ebp;
            frame.eip = regs.eip;
            frame.eflags = regs.eflags;
            // `frame.esp` is deliberately left alone: it is the slot `pushal` recorded for the
            // `popal` in the trap epilogue to ignore, so writing it would change nothing and claim
            // otherwise.
            return Ok(());
        }
        let s = crate::scheduler::SCHEDULER.read();
        let mut s = s.as_ref().unwrap().sync_access();
        let task = s.lookup_all_mut(tid.into());
        if let Some((_taskid, task)) = task {
            task.write_registers(regs)
                .map_err(|_| TargetError::NonFatal)
        } else {
            Err(TargetError::NonFatal)
        }
    }

    fn read_addrs(
        &mut self,
        start_addr: <Self::Arch as gdbstub::arch::Arch>::Usize,
        data: &mut [u8],
        _tid: gdbstub::common::Tid,
    ) -> gdbstub::target::TargetResult<usize, Self> {
        let src = unsafe { core::slice::from_raw_parts(start_addr as *const u8, data.len()) };
        data.copy_from_slice(src);
        Ok(data.len())
    }

    fn write_addrs(
        &mut self,
        start_addr: <Self::Arch as gdbstub::arch::Arch>::Usize,
        data: &[u8],
        _tid: gdbstub::common::Tid,
    ) -> gdbstub::target::TargetResult<(), Self> {
        let dst = unsafe { core::slice::from_raw_parts_mut(start_addr as *mut u8, data.len()) };
        dst.copy_from_slice(data);
        Ok(())
    }
}

impl gdbstub::target::ext::thread_extra_info::ThreadExtraInfo for DoorsTarget {
    /// Say which of the scheduler's tasks the debugger is holding, and which it is not.
    ///
    /// Without this a debugger has no way to tell a context it stopped from one it is only getting a
    /// snapshot of, which is the difference between editing a register and editing nothing.
    fn thread_extra_info(
        &self,
        tid: gdbstub::common::Tid,
        buf: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let text = if trap::single_step_is_honest(tid.get()) {
            "stopped for debugger"
        } else if trap::frame_of(tid.get()).is_some() {
            "snapshot only, not held"
        } else {
            "running"
        };
        let len = core::cmp::min(text.len(), buf.len());
        buf[..len].copy_from_slice(&text.as_bytes()[..len]);
        Ok(len)
    }
}

/// The stop the trap module recorded, as the reason a debugger is given.
///
/// The address width of the reason is the only thing that differs between the two x86 flavours this
/// kernel builds for, and none of the reasons reported here carries an address at all.
///
/// A tid of 0 means the scheduler had not recorded a task for the context that trapped, which cannot
/// be named to a debugger; a signal with no thread attached is the honest version of that.
fn stop_reason<U>(stop: trap::Stop) -> MultiThreadStopReason<U> {
    let tid = match NonZero::new(stop.tid) {
        Some(tid) => tid,
        None => return MultiThreadStopReason::Signal(gdbstub::common::Signal::SIGTRAP),
    };
    match stop.reason {
        trap::StopReason::SoftwareBreakpoint => MultiThreadStopReason::SwBreak(tid),
        trap::StopReason::HardwareBreakpoint => MultiThreadStopReason::HwBreak(tid),
        // A completed step is reported without a thread, which is what a debugger that asked for one
        // expects to hear back.
        trap::StopReason::Step => MultiThreadStopReason::DoneStep,
    }
}

/// The type for implementing the gdbstub BlockingEventLoop trait
enum GdbstubBlockingEventLoop {}

/// Which of the two things a running stub waits for happened.
enum RunningEvent<T> {
    /// A context stopped for the debugger.
    Stop(trap::Stop),
    /// Something arrived from the debugger.
    Incoming(T),
}

/// Wait for a stop and for the debugger at the same time.
///
/// These cannot be two awaits in a row: parked in one, the other has no way to raise the task, and a
/// breakpoint would sit unreported until the debugger happened to say something. So the read is
/// polled here and the same waker is handed to the trap module, which is what lets a trap wake it.
///
/// It is worth being blunt about why this is not a loop with a poll of each in turn: that burns the
/// executor's whole turn, and a task that keeps itself runnable the whole time starves every thread
/// in the kernel, including the one the debugger is trying to stop.
struct WaitForRunning<R> {
    /// The read half, which is ready when the debugger sends something.
    read: core::pin::Pin<alloc::boxed::Box<R>>,
}

impl<R, T> core::future::Future for WaitForRunning<R>
where
    R: core::future::Future<Output = T>,
{
    type Output = RunningEvent<T>;

    fn poll(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        // The stub is running, so a trap is allowed to raise it again.
        trap::note_stub_awake();
        // Registered before the slots are looked at, so a trap that lands in between still reaches
        // this task rather than being missed until the next one.
        trap::arm_stop_waker(cx.waker());
        if let Some(stop) = trap::next_stop() {
            return core::task::Poll::Ready(RunningEvent::Stop(stop));
        }
        let this = self.get_mut();
        if let core::task::Poll::Ready(item) = this.read.as_mut().poll(cx) {
            return core::task::Poll::Ready(RunningEvent::Incoming(item));
        }
        // And again, because a trap between the check above and the registration is already recorded
        // by now.
        if let Some(stop) = trap::next_stop() {
            return core::task::Poll::Ready(RunningEvent::Stop(stop));
        }
        core::task::Poll::Pending
    }
}

/// Wait a moment for either half of the debugger's next move: something stopped the kernel, or the
/// debugger typed something at us.
///
/// Both are polled rather than blocked on, because the kernel has to keep running to produce the
/// first of them: unlike a stub driving a machine it froze, this one is a task inside the thing it
/// debugs.
fn poll_running<C, Stop>(
    conn: &mut C,
    convert: fn(trap::Stop) -> Stop,
) -> Option<gdbstub::stub::run_blocking::Event<Stop>>
where
    C: gdbstub::conn::ConnectionExt,
{
    if let Some(stop) = trap::next_stop() {
        return Some(gdbstub::stub::run_blocking::Event::TargetStopped(convert(
            stop,
        )));
    }
    if let Ok(Some(_)) = conn.peek() {
        // The peek only looks; the byte itself goes to the stub, which wants it consumed.
        if let Ok(byte) = conn.read() {
            return Some(gdbstub::stub::run_blocking::Event::IncomingData(byte));
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
impl gdbstub::stub::run_blocking::BlockingEventLoop for GdbstubBlockingEventLoop {
    type Target = DoorsTarget;
    type Connection = OwnedDevice<Serial>;

    type StopReason = MultiThreadStopReason<u64>;

    fn wait_for_stop_reason(
        target: &mut Self::Target,
        conn: &mut Self::Connection,
    ) -> Result<
        gdbstub::stub::run_blocking::Event<Self::StopReason>,
        gdbstub::stub::run_blocking::WaitForStopReasonError<
            <Self::Target as gdbstub::target::Target>::Error,
            <Self::Connection as gdbstub::conn::Connection>::Error,
        >,
    > {
        loop {
            // A step the resume could not carry out is answered for what it was, through the same
            // reporting path as a real stop so the reason types stay in one place.
            if let Some(tid) = target.take_unheld_step() {
                return Ok(gdbstub::stub::run_blocking::Event::TargetStopped(
                    stop_reason(trap::Stop {
                        tid: tid.get(),
                        reason: trap::StopReason::Step,
                    }),
                ));
            }
            if let Some(event) = poll_running(conn, stop_reason) {
                return Ok(event);
            }
            // Nothing has stopped and the debugger has not spoken, so give the rest of the kernel the
            // processor. Without this the only context making progress would be this one, and a
            // breakpoint could never be reached.
            crate::scheduler::yield_task();
            for _ in 0..1000 {
                x86_64::instructions::nop();
            }
        }
    }

    fn on_interrupt(
        _target: &mut Self::Target,
    ) -> Result<Option<Self::StopReason>, <Self::Target as gdbstub::target::Target>::Error> {
        // Nothing is running that this stub can bring to a halt on command, so the interrupt is
        // acknowledged and the debugger pointed at whatever it wants next.
        Ok(Some(MultiThreadStopReason::Signal(
            gdbstub::common::Signal::SIGINT,
        )))
    }
}

#[cfg(target_arch = "x86")]
impl gdbstub::stub::run_blocking::BlockingEventLoop for GdbstubBlockingEventLoop {
    type Target = DoorsTarget;
    type Connection = OwnedDevice<Serial>;

    type StopReason = MultiThreadStopReason<u32>;

    fn wait_for_stop_reason(
        target: &mut Self::Target,
        conn: &mut Self::Connection,
    ) -> Result<
        gdbstub::stub::run_blocking::Event<Self::StopReason>,
        gdbstub::stub::run_blocking::WaitForStopReasonError<
            <Self::Target as gdbstub::target::Target>::Error,
            <Self::Connection as gdbstub::conn::Connection>::Error,
        >,
    > {
        // This used to be a bare `loop {}`, which meant the stub could never observe a stop reason
        // or any incoming gdb byte: attaching on a 32-bit machine configured with `gdbstub = true`
        // hung the kernel before the first packet was exchanged.
        loop {
            if let Some(tid) = target.take_unheld_step() {
                return Ok(gdbstub::stub::run_blocking::Event::TargetStopped(
                    stop_reason(trap::Stop {
                        tid: tid.get(),
                        reason: trap::StopReason::Step,
                    }),
                ));
            }
            if let Some(event) = poll_running(conn, stop_reason) {
                return Ok(event);
            }
            crate::scheduler::yield_task();
            for _ in 0..1000 {
                // SAFETY: `nop` has no architectural effect.
                unsafe { core::arch::asm!("nop") };
            }
        }
    }

    fn on_interrupt(
        _target: &mut Self::Target,
    ) -> Result<Option<Self::StopReason>, <Self::Target as gdbstub::target::Target>::Error> {
        Ok(Some(
            MultiThreadStopReason::Signal(gdbstub::common::Signal::SIGINT).into(),
        ))
    }
}

doors_macros::todo_item!("Put together a pull request for gdbstub for an async connection");
impl gdbstub::conn::Connection for OwnedDevice<Serial> {
    type Error = ();
    fn flush(&mut self) -> Result<(), Self::Error> {
        use crate::modules::serial::SerialTrait;
        self.sync_flush();
        Ok(())
    }

    fn write(&mut self, byte: u8) -> Result<(), Self::Error> {
        use crate::modules::serial::SerialTrait;
        self.sync_transmit(&[byte]);
        Ok(())
    }
}

impl gdbstub::conn::ConnectionExt for OwnedDevice<Serial> {
    fn peek(&mut self) -> Result<Option<u8>, Self::Error> {
        use core::sync::atomic::Ordering;
        let buffered = PEEKED.load(Ordering::Acquire);
        if buffered != NOTHING_PEEKED {
            return Ok(Some(buffered as u8));
        }
        match self.try_read() {
            Some(b) => {
                PEEKED.store(b as u32, Ordering::Release);
                Ok(Some(b))
            }
            None => Ok(None),
        }
    }

    fn read(&mut self) -> Result<u8, Self::Error> {
        use core::sync::atomic::Ordering;
        let buffered = PEEKED.swap(NOTHING_PEEKED, Ordering::AcqRel);
        if buffered != NOTHING_PEEKED {
            return Ok(buffered as u8);
        }
        Ok(self.sync_read_byte())
    }
}

/// synchonously run the gdb stub over a serial port
pub fn sync_run() {
    let mut target = DoorsTarget::new();
    loop {
        if let Some(c) = crate::kernel::SERIAL.take_device(1) {
            crate::VGA.print_str("Waiting for a debugger to connect over the serial port\r\n");
            // From here the context this runs on must never be stopped for a debugger; it is the one
            // answering the debugger.
            trap::session_start();
            let gdbstub = gdbstub::stub::GdbStub::new(c);
            let _ = gdbstub.run_blocking::<GdbstubBlockingEventLoop>(&mut target);
            // The debugger is gone: nothing is coming to service a trap left in the kernel's text,
            // and nothing is coming to release a context held by one.
            trap::session_end();
        } else {
            break;
        }
    }
}

/// The tcp port the gdbstub listens on when it is run over the network.
#[doors_macros::config_check_equals_attr(network, "true")]
const TCP_GDB_PORT: u16 = 1234;

/// The packet buffer a session is given, which bounds both directions of one request.
///
/// The tcp send queue in [crate::modules::network::tcp] is sized from this, because the stub escapes
/// every `$`, `}` and `#` as it writes a reply, so a full buffer becomes up to twice as many bytes on
/// the wire, and a byte the connection refuses to queue ends the session. It has to stay big enough
/// for the largest reply a debugger asks for by hand, which is the whole register set: this kernel's
/// [super::x86] core registers run to about 540 bytes, just over a thousand of the hex digits a
/// reply carries.
#[doors_macros::config_check_equals_attr(network, "true")]
const GDB_PACKET_BUFFER_SIZE: usize = 2048;

/// Asynchronously run the gdb stub over a tcp connection.
///
/// This is the network form of [run]: rather than borrowing a serial port, it listens on
/// [TCP_GDB_PORT] with the kernel's own tcp stack and serves whichever debugger connects. It is
/// started instead of [sync_run] when the machine configuration enables both the stub and the
/// network, because a connection carried by the protocol is the point: no special serial chardev
/// is needed on the host, and `target remote <kernel address>:1234` attaches directly.
///
/// One debugger is served at a time. A `continue` or a `step` releases whatever the stub was holding
/// and waits for the next trap, exactly as the serial [sync_run] does; see [super::trap] for what can
/// and cannot be held.
#[doors_macros::config_check_equals_attr(network, "true")]
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
pub async fn run_tcp() {
    use crate::modules::network::tcp::{Received, TcpListener};

    crate::VGA
        .print_str_async("Starting gdbstub over tcp\r\n")
        .await;
    let mut target = DoorsTarget::new();
    // Binding waits for the adapter, which is probed in parallel with boot, so this retries rather
    // than failing outright when the network is not up yet.
    let mut listener = loop {
        match TcpListener::bind(TCP_GDB_PORT).await {
            Ok(listener) => break listener,
            Err(_) => crate::executor::AsyncTask::yield_now().await,
        }
    };
    loop {
        crate::VGA
            .print_str_async("Waiting for a debugger to connect over tcp\r\n")
            .await;
        let connection = listener.accept().await;
        crate::VGA
            .print_str_async("A gdbstub tcp session started\r\n")
            .await;
        // This is the context the session is served from, and it is the one the network stack needs
        // in order to keep carrying the session, so it must never be stopped for the debugger.
        trap::session_start();
        let gdbstub = match gdbstub::stub::GdbStub::builder(connection)
            .packet_buffer_size(GDB_PACKET_BUFFER_SIZE)
            .build()
        {
            Ok(gdbstub) => gdbstub,
            Err(e) => {
                crate::VGA
                    .print_str_async(&alloc::format!(
                        "Gdbstub tcp session could not start {e:?}\r\n"
                    ))
                    .await;
                trap::session_end();
                continue;
            }
        };
        let gdb = gdbstub.run_state_machine(&mut target);
        let mut gdb = match gdb {
            Ok(gdb) => gdb,
            Err(e) => {
                crate::VGA
                    .print_str_async(&alloc::format!("Gdbstub tcp start error {:?}\r\n", e))
                    .await;
                trap::session_end();
                continue;
            }
        };
        loop {
            gdb = match gdb {
                gdbstub::stub::state_machine::GdbStubStateMachine::Idle(mut gdb) => {
                    match gdb.borrow_conn().read().await {
                        Received::Data(byte) => match gdb.incoming_data(&mut target, byte) {
                            Ok(next) => next,
                            Err(err) => {
                                crate::VGA
                                    .print_str_async(&alloc::format!(
                                        "Gdbstub tcp error {:?}\r\n",
                                        err
                                    ))
                                    .await;
                                break;
                            }
                        },
                        // The debugger hung up; drop the session and wait for the next one.
                        Received::End => break,
                    }
                }
                gdbstub::stub::state_machine::GdbStubStateMachine::Running(mut gdb) => {
                    // Both halves of "what happens next" are awaited together: a context stopping for
                    // the debugger, and the debugger talking (a break interrupt is just a byte). The
                    // wait parks rather than polling, which is what leaves the rest of the kernel the
                    // processor it needs to reach a breakpoint in the first place.
                    //
                    // A step the resume could not carry out is reported here rather than waited on, so
                    // the debugger is not left hanging on a stop that is never going to arrive.
                    let event = match target.take_unheld_step() {
                        Some(tid) => RunningEvent::Stop(trap::Stop {
                            tid: tid.get(),
                            reason: trap::StopReason::Step,
                        }),
                        None => {
                            let connection = gdb.borrow_conn();
                            WaitForRunning {
                                read: alloc::boxed::Box::pin(connection.read()),
                            }
                            .await
                        }
                    };
                    match event {
                        RunningEvent::Stop(stop) => {
                            crate::VGA.print_str(&alloc::format!(
                                "A gdbstub stop is reported {:?}\r\n",
                                stop
                            ));
                            match gdb.report_stop(&mut target, stop_reason(stop)) {
                                Ok(next) => next,
                                Err(err) => {
                                    crate::VGA
                                        .print_str_async(&alloc::format!(
                                            "Gdbstub tcp stop report error {:?}\r\n",
                                            err
                                        ))
                                        .await;
                                    break;
                                }
                            }
                        }
                        RunningEvent::Incoming(Received::Data(byte)) => {
                            match gdb.incoming_data(&mut target, byte) {
                                Ok(next) => next,
                                Err(err) => {
                                    crate::VGA
                                        .print_str_async(&alloc::format!(
                                            "Gdbstub tcp error {:?}\r\n",
                                            err
                                        ))
                                        .await;
                                    break;
                                }
                            }
                        }
                        // The debugger hung up.
                        RunningEvent::Incoming(Received::End) => break,
                    }
                }
                gdbstub::stub::state_machine::GdbStubStateMachine::CtrlCInterrupt(gdb) => {
                    // Nothing runs that this stub can bring to a halt on command, so the interrupt is
                    // acknowledged and the debugger told, which lets it read whatever it wants next.
                    match gdb.interrupt_handled(
                        &mut target,
                        Some(MultiThreadStopReason::Signal(
                            gdbstub::common::Signal::SIGINT,
                        )),
                    ) {
                        Ok(next) => next,
                        Err(err) => {
                            crate::VGA
                                .print_str_async(&alloc::format!(
                                    "Gdbstub tcp interrupt error {:?}\r\n",
                                    err
                                ))
                                .await;
                            break;
                        }
                    }
                }
                gdbstub::stub::state_machine::GdbStubStateMachine::Disconnected(_gdb) => break,
            };
        }
        // The session is over, whether the debugger detached, hung up, or asked for something this
        // stub cannot do. Anything still patched is a trap no one is coming to service, and anything
        // still held is a context no one is coming to release.
        crate::VGA.print_str(&alloc::format!(
            "The gdbstub session ended after {} breakpoint traps\r\n",
            trap::BREAKPOINT_TRAPS.load(core::sync::atomic::Ordering::Relaxed)
        ));
        trap::session_end();
        crate::VGA
            .print_str_async("A gdbstub tcp session ended\r\n")
            .await;
    }
}

/// asynchonously run the gdb stub over a serial port
///
/// The session is driven from the async executor rather than from the polled thread [sync_run] uses,
/// so the byte stream is looked at with the same non-blocking discipline.
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
pub async fn run() {
    crate::VGA.print_str_async("Starting gdb stub\r\n").await;
    let mut target = DoorsTarget::new();
    loop {
        crate::VGA
            .print_str_async("Starting a gdbstub instance\r\n")
            .await;
        let Some(c) = crate::kernel::SERIAL.take_device(1) else {
            // There is no second chance at a port the kernel has run out of.
            break;
        };
        trap::session_start();
        let gdbstub = gdbstub::stub::GdbStub::new(c);
        let mut gdb = match gdbstub.run_state_machine(&mut target) {
            Ok(gdb) => gdb,
            Err(e) => {
                if e.is_connection_error() {
                    crate::VGA.print_str(&alloc::format!("Connection error {:?}\r\n", e));
                }
                if e.is_target_error() {
                    crate::VGA.print_str(&alloc::format!("Target error {:?}\r\n", e));
                }
                trap::session_end();
                break;
            }
        };
        use crate::modules::serial::SerialTrait;
        use futures::StreamExt;
        loop {
            gdb = match gdb {
                gdbstub::stub::state_machine::GdbStubStateMachine::Idle(mut gdb) => {
                    // The port's stream is awaited rather than polled, so a session that goes quiet
                    // gives the executor back to the rest of the kernel instead of spinning on it.
                    let byte = {
                        let mut stream = gdb.borrow_conn().read_stream();
                        stream.next().await
                    };
                    match byte {
                        Some(byte) => match gdb.incoming_data(&mut target, byte) {
                            Ok(next) => next,
                            Err(err) => {
                                crate::VGA
                                    .print_str_async(&alloc::format!("Gdbstub error {:?}\r\n", err))
                                    .await;
                                break;
                            }
                        },
                        // The port is gone; there is nothing to read it any more.
                        None => break,
                    }
                }
                gdbstub::stub::state_machine::GdbStubStateMachine::Running(mut gdb) => {
                    // As in [run_tcp]: a stop and the debugger's own bytes are waited for together,
                    // and the wait parks so the kernel can reach a breakpoint at all. A step that could
                    // not be carried out is reported rather than waited on.
                    let event = match target.take_unheld_step() {
                        Some(tid) => RunningEvent::Stop(trap::Stop {
                            tid: tid.get(),
                            reason: trap::StopReason::Step,
                        }),
                        None => {
                            let mut stream = gdb.borrow_conn().read_stream();
                            WaitForRunning {
                                read: alloc::boxed::Box::pin(stream.next()),
                            }
                            .await
                        }
                    };
                    match event {
                        RunningEvent::Stop(stop) => {
                            crate::VGA.print_str(&alloc::format!(
                                "A gdbstub stop is reported {:?}\r\n",
                                stop
                            ));
                            match gdb.report_stop(&mut target, stop_reason(stop)) {
                                Ok(next) => next,
                                Err(err) => {
                                    crate::VGA
                                        .print_str_async(&alloc::format!(
                                            "Gdbstub stop report error {:?}\r\n",
                                            err
                                        ))
                                        .await;
                                    break;
                                }
                            }
                        }
                        RunningEvent::Incoming(Some(byte)) => {
                            match gdb.incoming_data(&mut target, byte) {
                                Ok(next) => next,
                                Err(err) => {
                                    crate::VGA
                                        .print_str_async(&alloc::format!(
                                            "Gdbstub error {:?}\r\n",
                                            err
                                        ))
                                        .await;
                                    break;
                                }
                            }
                        }
                        RunningEvent::Incoming(None) => break,
                    }
                }
                gdbstub::stub::state_machine::GdbStubStateMachine::CtrlCInterrupt(gdb) => match gdb
                    .interrupt_handled(
                        &mut target,
                        Some(MultiThreadStopReason::Signal(
                            gdbstub::common::Signal::SIGINT,
                        )),
                    ) {
                    Ok(next) => next,
                    Err(err) => {
                        crate::VGA
                            .print_str_async(&alloc::format!(
                                "Gdbstub interrupt error {:?}\r\n",
                                err
                            ))
                            .await;
                        break;
                    }
                },
                gdbstub::stub::state_machine::GdbStubStateMachine::Disconnected(_gdb) => break,
            };
        }
        // As in [run_tcp]: the debugger has gone, so put back anything it left patched and let go of
        // anything it left holding.
        trap::session_end();
    }
}
