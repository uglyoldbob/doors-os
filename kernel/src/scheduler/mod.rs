//! Code for the task/thread scheduler of the kernel.

#[cfg(target_arch = "x86")]
use crate::gdbstub::x86::reg::X86CoreRegs;
#[cfg(target_arch = "x86_64")]
use crate::gdbstub::x86::reg::X86_64CoreRegs;
#[cfg(target_arch = "x86_64")]
mod x86_64;
use futures::StreamExt;
#[cfg(target_arch = "x86_64")]
use x86_64::*;
#[cfg(target_arch = "x86")]
mod x86;
#[cfg(target_arch = "x86")]
use x86::*;
#[cfg(target_arch = "arm")]
mod arm;
#[cfg(target_arch = "arm")]
use arm::*;

use alloc::{boxed::Box, vec::Vec};
use spin::RwLock;

use crate::{
    kernel::SystemTrait,
    modules::timer::{TimerInstance, TimerInstanceTrait, TimerTrait, WeakTimerInstance},
    Arc, IrqGuarded, IrqGuardedInner, IrqGuardedUse, IrqNumbers, IrqStreamReader, IrqStreamWriter,
    NotSafeForInterrupts, TaskId,
};

doors_macros::todo_item!("Create a guard page for stack");

/// The current status of a task in the kernel
#[derive(PartialEq)]
enum TaskStatus {
    /// The task can run
    Runnable,
    /// The task has completed
    Completed,
}

/// A general purpose task or thread in the kernel
pub struct Task {
    /// The context of the task
    context: Option<Context>,
    /// The page table data
    page_table_data: PageTableData,
    /// The status of the task
    status: TaskStatus,
    /// The initial function of the task
    _f: Option<fn()>,
    /// The thread stack
    stack: Option<Stack>,
}

doors_macros::todo_item!("Figure out a way to lock a task onto a specific processor?");

impl Task {
    /// Print the task
    pub fn print(&self) {
        crate::VGA.print_str(&alloc::format!("Context is {:x?}\r\n", self.context));
    }

    #[cfg(target_arch = "x86_64")]
    /// Update register contents for a thread that is not currently running
    pub fn write_registers(&mut self, regs: &X86_64CoreRegs) -> Result<(), ()> {
        if let Some(stack) = &mut self.stack {
            if let Some(con) = &mut self.context {
                con.stack_write(stack, regs)
            } else {
                Err(())
            }
        } else {
            Err(())
        }
    }

    #[cfg(target_arch = "x86")]
    /// Update register contents for a thread that is not currently running
    pub fn write_registers(&mut self, regs: &X86CoreRegs) -> Result<(), ()> {
        if let Some(stack) = &mut self.stack {
            if let Some(con) = &mut self.context {
                con.stack_write(stack, regs)
            } else {
                Err(())
            }
        } else {
            Err(())
        }
    }

    /// Look at the context for a task (primarily for a debugger)
    pub fn examine_context(&self) -> Option<&Context> {
        self.context.as_ref()
    }

    /// Look up any required registers on the stack
    ///
    /// Returns [None] for a task whose saved stack pointer does not describe a frame that is wholly
    /// inside its own stack, which is what a debugger gets told when it asks for registers the
    /// kernel cannot honestly supply.
    pub fn examine_stack(&self) -> Option<(&Context, StackContext)> {
        if let Some(stack) = &self.stack {
            self.context.as_ref().and_then(|con| con.stack_read(stack))
        } else {
            None
        }
    }

    /// Construct the task from the currently running function
    fn running() -> Self {
        Self {
            context: None,
            status: TaskStatus::Runnable,
            page_table_data: PageTableData::from_current(),
            _f: None,
            stack: None,
        }
    }
}

/// The scheduler object
pub static SCHEDULER: RwLock<Option<Scheduler>> = RwLock::new(None);

/// The actual contents of a scheduler
pub struct InnerScheduler {
    /// The list of tasks local to the scheduler
    local_tasks: Vec<(TaskId, Task)>,
    /// The currently executing task
    cur_task: (TaskId, Task),
    /// The next task index to swap to
    next_task_index: usize,
    /// The timer instance for the scheduler
    timer: Option<TimerInstance>,
    /// Completed tasks
    completed: IrqStreamWriter<(crate::common::TaskId, Task)>,
    /// Receiver for completed tasks
    task_killer: Option<IrqStreamReader<(crate::common::TaskId, Task)>>,
}

impl InnerScheduler {
    /// Create a new scheduler, using the specified task id as the starting task
    pub fn new(id: TaskId, com: &IrqGuardedInner) -> Self {
        let cq = crate::common::new_irq_stream(&com, 10, 10);
        crate::common::running_task_id_set(id.value());
        Self {
            local_tasks: Vec::new(),
            cur_task: (id, Task::running()),
            next_task_index: 0,
            timer: None,
            completed: cq.1,
            task_killer: Some(cq.0),
        }
    }

    /// Create an iterator over all tasks for this scheduler
    pub fn iter(&self) -> core::slice::Iter<'_, (TaskId, Task)> {
        self.local_tasks.iter()
    }

    /// Try to get thread details by thread id, including the running task
    ///
    /// The running task is not in [InnerScheduler::local_tasks] (the tick swaps it with the entry it
    /// switches to), so a debugger naming the task that took a trap has to be pointed here as well.
    /// Note that its saved [Task::context] is empty while it runs, precisely because it is the one
    /// executing; a debugger asking about it is answered from the trap frame instead.
    pub fn lookup_all(&self, id: TaskId) -> Option<&(TaskId, Task)> {
        if self.cur_task.0 == id {
            Some(&self.cur_task)
        } else {
            self.lookup(id)
        }
    }

    /// Try to get mutable thread details by thread id, including the running task
    pub fn lookup_all_mut(&mut self, id: TaskId) -> Option<&mut (TaskId, Task)> {
        if self.cur_task.0 == id {
            Some(&mut self.cur_task)
        } else {
            self.lookup_mut(id)
        }
    }

    /// Try to get thread details by thread id
    pub fn lookup(&self, id: TaskId) -> Option<&(TaskId, Task)> {
        self.local_tasks.iter().find(|a| a.0 == id)
    }

    /// Try to get mutable thread details by thread id
    pub fn lookup_mut(&mut self, id: TaskId) -> Option<&mut (TaskId, Task)> {
        self.local_tasks.iter_mut().find(|a| a.0 == id)
    }

    /// Print all tasks
    pub fn print(&self) {
        crate::VGA.print_str(&alloc::format!(
            "There are {} tasks\r\n",
            self.local_tasks.len()
        ));
        for (_id, t) in &self.local_tasks {
            doors_macros::todo_item!("Use the task id in the print function");
            t.print();
        }
        crate::VGA.sync_flush();
    }
}

/// The struct shared to the interrupt handler
pub struct SchedulerProtected(IrqGuarded<InnerScheduler>);

/// The thread scheduler for the kernel
pub struct Scheduler {
    /// The protected data
    i: Arc<SchedulerProtected>,
}

/// The legacy irq number the scheduling tick arrives on.
///
/// The x86 machines take their tick from the timer wired to the legacy timer line, which is also
/// the line the scheduler's guards mask. It is the line that a tick has to name when it
/// acknowledges itself at the interrupt controller, because the acknowledgement cannot always be
/// made by the tick handler's own epilogue (see `irq_finisher`).
#[cfg(not(target_arch = "arm"))]
pub(crate) const TICK_IRQ: u8 = 0;

impl Scheduler {
    /// Construct a new scheduler
    pub fn new(id: TaskId) -> Self {
        #[cfg(not(target_arch = "arm"))]
        let com = IrqGuardedInner::new(IrqNumbers::Only1(TICK_IRQ), false, true, |_| {}, |_| {});
        // On arm the scheduling tick arrives on a real nvic line that the legacy irq 0 trick
        // cannot mask, so all interrupts must be disabled to guard the scheduler instead.
        #[cfg(target_arch = "arm")]
        let com = IrqGuardedInner::new(IrqNumbers::None, true, false, |_| {}, |_| {});
        let i = IrqGuarded::new(InnerScheduler::new(id, &com), &com);
        Self {
            i: Arc::new(SchedulerProtected(i)),
        }
    }

    /// Access the scheduler data from a synchronous non-interrupt context
    pub fn sync_access(&self) -> IrqGuardedUse<'_, InnerScheduler, NotSafeForInterrupts> {
        self.i.0.sync_access()
    }

    /// Set the status of the current task to completed
    fn task_completed(&self) -> ! {
        {
            let mut this = self.i.0.sync_access();
            this.cur_task.1.status = TaskStatus::Completed;
        }
        self.yield_task();
        loop {
            crate::idle();
        }
    }

    /// Retrieve the task id of the current task
    pub fn cur_task_id(&self) -> TaskId {
        let this = self.i.0.sync_access();
        this.cur_task.0
    }

    /// A panic helper for the scheduler
    #[inline(never)]
    fn panic(val: usize) -> ! {
        loop {
            core::hint::black_box(val);
        }
    }

    /// The interrupt handler for the timer
    #[inline(never)]
    fn handle_interrupt(this: &Arc<SchedulerProtected>, timer: WeakTimerInstance) {
        use crate::modules::timer::TimerInstanceTrait;
        // Never preempt a context that currently holds a spin lock. A descheduled lock holder
        // can never release the lock, and every spin waiter would then wedge forever, which
        // includes the timer interrupt handler itself. Just re-arm the tick and try again on
        // the next interrupt, by which time the lock will normally have been released.
        if crate::common::preempt_get() > 0 {
            if let Some(t) = timer.upgrade() {
                t.start_oneshot();
            }
            drop(timer);
            return;
        }
        let mut this = this.0.interrupt_access();

        loop {
            if this.local_tasks.is_empty() {
                if let Some(t) = timer.upgrade() {
                    t.start_oneshot();
                }
                drop(timer);
                return;
            }
            // The stored index is taken modulo the list. A task that completes is removed from the
            // list, and the tick that lands afterwards has to stay inside what is left rather than
            // index past its end.
            let next_task_index = this.next_task_index % this.local_tasks.len();
            let t: &mut InnerScheduler = &mut this;
            if t.cur_task.1.context.is_some() {
                Self::panic(1);
            }
            match t.local_tasks[next_task_index].1.status {
                TaskStatus::Runnable => {
                    // Ask for the entry after this one on the next tick, wrapping round the list.
                    //
                    // This used to advance only while `(index + 2) < len`, which never visited the
                    // last entry: a task added once two others were already there was swapped into
                    // the running slot by nothing, and so never executed at all. A debugger cannot
                    // stop a task that never runs, however it is named, and neither can anything else
                    // that expects the kernel to multitask more than two threads.
                    t.next_task_index = (next_task_index + 1) % t.local_tasks.len();
                    t.local_tasks[next_task_index].1.page_table_data.install();
                    let new_context = match t.local_tasks[next_task_index].1.context.take() {
                        Some(c) => c,
                        None => Self::panic(2),
                    };
                    let mut old_context = Context::default();
                    unsafe { Context::thread_save(&mut old_context) };
                    old_context.preempt = crate::common::preempt_get();
                    old_context.irq = crate::common::irq_depth();
                    if t.cur_task.1.context.replace(old_context).is_some() {
                        Self::panic(3);
                    }
                    core::mem::swap(&mut t.local_tasks[next_task_index], &mut t.cur_task);
                    crate::common::running_task_id_set(t.cur_task.0.value());
                    drop(this);
                    if let Some(t) = timer.upgrade() {
                        t.start_oneshot();
                    }
                    drop(timer);
                    crate::common::preempt_set(new_context.preempt);
                    crate::common::irq_depth_set(new_context.irq);
                    return unsafe { Context::thread_restore(&new_context) };
                }
                TaskStatus::Completed => {
                    let a = this.local_tasks.swap_remove(next_task_index);
                    this.completed.push_interrupt(a);
                    crate::nop();
                    crate::nop();
                    crate::nop();
                    crate::nop();
                    crate::nop();
                    crate::nop();
                }
            }
        }
    }

    /// Setup the timer and start scheduling tasks with the timer
    pub fn timer_setup(&self, stack_start: usize, stack_size: usize) {
        use crate::modules::timer::TimerInstanceTrait;
        let s2 = self.i.clone();
        let irqnums = self.i.0.irqs();
        for i in irqnums {
            crate::SYSTEM.read().disable_irq(i);
        }
        {
            let mut this = self.i.0.interrupt_access();
            {
                let stack = Stack::helper(stack_start, stack_size);
                this.cur_task.1.stack.replace(Stack::from_existing(stack));
            }
            let mut t = crate::kernel::TIMERS.sync_lock();
            let timer = t.module(0);
            let mut t2 = timer.sync_lock();
            let t3 = t2
                .get_timer(
                    0,
                    100,
                    crate::modules::timer::TimerCallbackWithUsage::Multiple(Arc::new(Box::new(
                        move |timer| Self::handle_interrupt(&s2, timer),
                    ))),
                )
                .unwrap();
            this.timer.replace(t3);
        }
        let irqnums = self.i.0.irqs();
        for i in irqnums {
            crate::SYSTEM.read().enable_irq(i);
        }
        {
            let mut this = self.i.0.sync_access();
            this.timer.as_mut().unwrap().start_oneshot();
        }
    }

    /// Spawn a new thread
    pub fn spawn_thread(&self, t: fn()) {
        let task = Task::new(PageTableData::from_current(), t);
        self.add_task(task);
    }

    /// Start the task terminator
    pub async fn task_terminator(&self) {
        let tk = {
            let mut this = self.i.0.sync_access();
            this.task_killer.take()
        };
        if let Some(mut tk) = tk {
            let _ = crate::executor::spawn(async move {
                while let Some(t) = tk.next().await {
                    drop(t);
                }
            });
        }
    }

    /// Yield the current task
    pub fn yield_task(&self) {
        let t = {
            let this = self.i.0.sync_access();
            if let Some(timer) = &this.timer {
                let t = timer.clone();
                Some(t)
            } else {
                None
            }
        };
        if let Some(timer) = t {
            timer.manually_trigger();
        }
    }

    /// Add a task
    fn add_task(&self, task: Task) -> TaskId {
        let mut this = self.i.0.sync_access();
        let tid = TaskId::default();
        this.local_tasks.push((tid, task));
        tid
    }

    /// Print all tasks
    pub fn print(&self) {
        let this = self.i.0.sync_access();
        this.print();
    }
}

/// Yield the rest of the current slice of time for the current task
pub fn yield_task() {
    if let Some(s) = SCHEDULER.read().as_ref() {
        s.yield_task();
    }
}
