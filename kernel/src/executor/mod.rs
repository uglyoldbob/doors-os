//! This module holds code for the async executor used in the kernel.
//! TODO: use a kernel config to specify the size of waker queues

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};

use crate::TaskId;

/// An example struct that is non sendable
pub struct NonSendable {
    /// The non-sendable element
    elem: alloc::rc::Rc<u32>,
}

impl Default for NonSendable {
    fn default() -> Self {
        Self {
            elem: alloc::rc::Rc::new(0),
        }
    }
}

impl NonSendable {
    /// Do the thing
    pub fn do_thing(&mut self) {
        self.elem = (*self.elem + 1).into();
    }
}

doors_macros::todo_item!("Actually use the asynchronous local tasks");
/// A task for the kernel
#[allow(unused)]
pub struct LocalAsyncTask<'a> {
    /// The id for the task. This is unique across all tasks in the system.
    id: TaskId,
    /// The future that the task executes
    future: core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = ()> + 'a>>,
}

impl<'a> LocalAsyncTask<'a> {
    /// Construct a new task with a future.
    pub fn new(future: impl core::future::Future<Output = ()> + 'a) -> Self {
        Self {
            id: TaskId::default(),
            future: alloc::boxed::Box::pin(future),
        }
    }

    /// Poll the task
    #[allow(unused)]
    fn poll(&mut self, context: &mut core::task::Context) -> core::task::Poll<()> {
        self.future.as_mut().poll(context)
    }

    /// Yield the task to other tasks in the same priority
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn yield_now() {
        /// Yield implementation
        struct YieldNow {
            /// Has the task already yielded?
            yielded: bool,
        }

        impl Future for YieldNow {
            type Output = ();

            #[track_caller]
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.yielded {
                    return Poll::Ready(());
                }
                self.yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }

        YieldNow { yielded: false }.await;
    }
}

/// A task for the kernel
pub struct AsyncTask<'a> {
    /// The id for the task. This is unique across all tasks in the system.
    id: TaskId,
    /// The future that the task executes
    future: core::pin::Pin<alloc::boxed::Box<dyn core::future::Future<Output = ()> + Send + 'a>>,
    /// Number of times it has been polled
    polled: usize,
}

impl<'a> AsyncTask<'a> {
    /// Construct a new task with a future.
    pub fn new(future: impl core::future::Future<Output = ()> + Send + 'a) -> Self {
        Self {
            id: TaskId::default(),
            future: alloc::boxed::Box::pin(future),
            polled: 0,
        }
    }

    /// Poll the task
    fn poll(&mut self, context: &mut core::task::Context) -> core::task::Poll<()> {
        self.future.as_mut().poll(context)
    }

    /// Yield the task to other tasks in the same priority
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn yield_now() {
        /// Yield implementation
        struct YieldNow {
            /// Has the task already yielded?
            yielded: bool,
        }

        impl Future for YieldNow {
            type Output = ();

            #[track_caller]
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.yielded {
                    return Poll::Ready(());
                }
                self.yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }

        YieldNow { yielded: false }.await;
    }
}

/// Convenience type for the storage and processing of task ids in a task list.
type TaskListType<T> = crossbeam::queue::ArrayQueue<T>;

/// How many wake-ups were discarded because the run queue was full.
///
/// A discarded wake-up is a task that is never polled again: nothing re-raises it, because the
/// event it was waiting for has already been taken. There is nothing a waker can do about it, so
/// the number exists to be read when a task has gone missing: the queue is sized far above the
/// number of tasks that can exist, and a count that stays at zero says a stall was not this.
pub static WAKE_DROPPED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// A waker for a task in a task list
struct TaskListWaker {
    /// The task id of the task to wake
    id: TaskId,
    /// The list of tasks of the associated list
    tasks: alloc::sync::Arc<TaskListType<TaskId>>,
}

impl TaskListWaker {
    /// Construct a new waker for the specified task and task list
    fn new_waker(id: TaskId, tasks: alloc::sync::Arc<TaskListType<TaskId>>) -> Waker {
        Waker::from(alloc::sync::Arc::new(Self { id, tasks }))
    }

    /// wakeup the task.
    fn wake_task(&self) {
        if self.tasks.push(self.id).is_err() {
            WAKE_DROPPED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl alloc::task::Wake for TaskListWaker {
    fn wake(self: alloc::sync::Arc<Self>) {
        self.wake_task();
    }

    fn wake_by_ref(self: &alloc::sync::Arc<Self>) {
        self.wake_task();
    }
}

/// A list of tasks to be executed
pub struct TaskList {
    /// The list of task ids associated with the list
    tasks: alloc::sync::Arc<TaskListType<TaskId>>,
}

impl Default for TaskList {
    fn default() -> Self {
        // The queue has to hold every wake-up raised between two polls of the executor, and a push
        // that fails is a wake-up that is lost for good: nothing re-raises it, and on a single
        // processor the executor is preempted rather than running alongside the interrupt that
        // found no room, so it cannot drain itself out of the problem. A task left off the list
        // never runs again, which for the network receive task looks exactly like a dead peer, so
        // the capacity is set far above the number of tasks that can exist.
        Self {
            tasks: alloc::sync::Arc::new(TaskListType::new(1024)),
        }
    }
}

impl TaskList {
    /// Is the list empty?
    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Add a task id to the list
    fn add(&self, taskid: TaskId) -> Result<(), ()> {
        self.tasks.push(taskid).map_err(|_| ())
    }

    /// Pop a task from the list
    fn pop(&self) -> Option<TaskId> {
        self.tasks.pop()
    }

    /// Copy the number of times that tasks have been polled
    fn copy_polls(
        &mut self,
        taskid: TaskId,
        task: &AsyncTask<'_>,
        polled: &mut [Option<usize>; 6],
    ) {
        if taskid.0 < polled.len() {
            polled[taskid.0] = Some(task.polled);
        }
    }

    /// Run tasks in the list
    fn run(
        &mut self,
        all_tasks: &mut alloc::collections::BTreeMap<TaskId, AsyncTask>,
        wakers: &mut alloc::collections::BTreeMap<TaskId, Waker>,
        polled: &mut [Option<usize>; 6],
        current_task_id: &crate::LockedArc<Option<TaskId>>,
    ) {
        if let Some(taskid) = self.tasks.pop() {
            let task = all_tasks.get_mut(&taskid);
            let Some(task) = task else {
                // The wake-up named a task that has since finished. There is nothing to poll and
                // nothing to recover: the waker that raised it belongs to work already abandoned.
                return;
            };
            {
                let waker = wakers
                    .entry(taskid)
                    .or_insert_with(|| TaskListWaker::new_waker(taskid, self.tasks.clone()));
                let mut context = core::task::Context::from_waker(waker);
                task.polled += 1;
                self.copy_polls(taskid, task, polled);
                *current_task_id.sync_lock() = Some(task.id);
                match task.poll(&mut context) {
                    core::task::Poll::Ready(()) => {
                        all_tasks.remove(&taskid);
                        wakers.remove(&taskid);
                    }
                    core::task::Poll::Pending => {}
                }
                *current_task_id.sync_lock() = None;
            }
        }
    }
}

/// The async executor for the kernel
#[derive(Default)]
pub struct Executor<'a> {
    /// The list of all tasks in the executor
    all_tasks: alloc::collections::BTreeMap<TaskId, AsyncTask<'a>>,
    /// The list of all tasks specific to this executor
    local_tasks: alloc::collections::BTreeMap<TaskId, LocalAsyncTask<'a>>,
    /// The list of wakers for all tasks
    wakers: alloc::collections::BTreeMap<TaskId, Waker>,
    /// The basic list of tasks for the executor
    basic_tasks: TaskList,
    /// The number of times that tasks have been polled
    polled: [Option<usize>; 6],
}

impl<'a> Executor<'a> {
    /// Spawn a new task that always runs on this executor
    pub fn spawn_local<F: Future<Output = ()> + 'a>(&mut self, task: F) -> Result<(), ()> {
        let task = LocalAsyncTask::new(task);
        let id = task.id;
        if self.local_tasks.insert(id, task).is_some() {
            panic!("Task already spawned");
        }
        self.basic_tasks.add(id)
    }

    /// Spawn a task using a future
    pub fn spawn_closure_local<F>(&mut self, c: F) -> Result<(), ()>
    where
        F: Future<Output = ()> + 'a,
    {
        self.spawn_local(c)
    }

    /// Spawn a new task
    fn spawn_task(&mut self, task: AsyncTask<'a>) -> Result<(), ()> {
        let id = task.id;
        if self.all_tasks.insert(id, task).is_some() {
            panic!("Task already spawned");
        }
        self.basic_tasks.add(id)
    }

    /// Spawn a future
    pub fn spawn<F>(&mut self, c: F) -> Result<(), ()>
    where
        F: Future<Output = ()> + Send + 'a,
    {
        let task = AsyncTask::new(c);
        self.spawn_task(task)
    }

    /// Runs tasks
    fn run_tasks(&mut self, cur: &crate::LockedArc<Option<TaskId>>) {
        self.basic_tasks
            .run(&mut self.all_tasks, &mut self.wakers, &mut self.polled, cur);
    }

    /// Get the polls for all tasks
    fn get_polls(&mut self) {
        for p in &mut self.polled {
            *p = None;
        }
        for (id, task) in self.all_tasks.iter() {
            if id.0 < self.polled.len() {
                self.polled[id.0] = Some(task.polled);
            }
        }
    }

    /// Is the task list empty
    pub fn task_list_empty(&self) -> bool {
        self.basic_tasks.is_empty()
    }

    /// Run the executor
    pub fn run(&mut self, cur: &crate::LockedArc<Option<TaskId>>) {
        self.run_tasks(cur);
        self.get_polls();
    }
}

/// Represents the global executor for the kernel
/// This will become more complicated when multi-processor support is added.
pub struct GlobalExecutor {
    /// The executor that the tasks of this global executor are run on
    executor: crate::LockedArc<Executor<'static>>,
    /// The list of all tasks specific to this executor
    local_tasks: crate::LockedArc<alloc::collections::BTreeMap<TaskId, AsyncTask<'static>>>,
    /// The current task
    current_task_id: crate::LockedArc<Option<TaskId>>,
    /// Data stored for each task
    task_data:
        crate::AsyncLockedArc<BTreeMap<TaskId, Vec<doors_macros2::backtrace::location::Location>>>,
}

impl GlobalExecutor {
    /// Build a new Global Executor
    pub fn new(executor: Executor<'static>) -> Self {
        Self {
            executor: crate::LockedArc::new(executor),
            local_tasks: crate::LockedArc::new(alloc::collections::BTreeMap::new()),
            current_task_id: crate::LockedArc::new(None),
            task_data: crate::AsyncLockedArc::new(BTreeMap::new()),
        }
    }

    /// Run the global executor
    pub fn run(&self) -> ! {
        loop {
            {
                let mut e = self.executor.sync_lock();
                e.run(&self.current_task_id);
            }
            {
                let mut e = self.executor.sync_lock();
                let mut t = self.local_tasks.sync_lock();
                while let Some(t) = t.pop_first() {
                    e.spawn_task(t.1).unwrap();
                }
            }
            // Work out whether there is nothing left to do under the locks, then let them go before
            // halting.
            //
            // This used to call `idle_if` with both locks still held. They are spin locks, and a
            // context holding one has a non-zero preempt count, which is exactly what
            // [crate::scheduler::Scheduler::handle_interrupt] refuses to switch away from. A tick that
            // arrived over a halted lock holder therefore re-armed itself and went straight back to the
            // halt, so nothing else ran at all: every thread stayed unscheduled for as long as the
            // executor had nothing to poll, including the thread a debugger is trying to stop.
            //
            // The first check is only a guess about whether it is worth entering the critical section;
            // the answer that decides the halt has to be produced inside the closure, because
            // [crate::idle_if] masks interrupts before it calls `f` and only a wake-up raised from that
            // point on is covered by opening the interrupt flag and halting atomically. A wake-up that
            // landed between the locks above and that mask left a task sitting on the run queue while
            // this context halted, and the queue is not revisited until some *other* interrupt arrives:
            // a tick of latency per wake while the tick runs, and a stall with nothing left to raise an
            // interrupt on a machine that has no periodic timer. The guards drop when the closure
            // returns, so the halt is still taken lock free.
            let maybe_idle = {
                let e = self.executor.sync_lock();
                let t = self.local_tasks.sync_lock();
                e.task_list_empty() && t.is_empty()
            };
            if maybe_idle {
                crate::idle_if(|| {
                    let e = self.executor.sync_lock();
                    let t = self.local_tasks.sync_lock();
                    e.task_list_empty() && t.is_empty()
                });
            }
        }
    }

    /// Get the currently running async task id
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn get_current_task_id(&self) -> Option<TaskId> {
        *self.current_task_id.sync_lock()
    }

    #[cfg(feature = "backtrace")]
    /// Register location data for a task
    pub async fn register_task_location(&self, td: doors_macros2::backtrace::location::Location) {
        if let Some(t) = *self.current_task_id.sync_lock() {
            let mut a = self.task_data.sync_lock();
            let b: &mut BTreeMap<TaskId, Vec<doors_macros2::backtrace::location::Location>> =
                &mut a;
            //crate::VGA.print_str(&alloc::format!("Pushing {:?}\r\n", td));
            if let Some(c) = b.get_mut(&t) {
                c.push(td);
            } else {
                b.insert(t, alloc::vec![td]);
            }
        }
    }

    #[cfg(feature = "backtrace")]
    /// Register location data for a task
    pub async fn unregister_task_location(&self, td: doors_macros2::backtrace::location::Location) {
        if let Some(t) = *self.current_task_id.sync_lock() {
            let mut a = self.task_data.sync_lock();
            let b: &mut BTreeMap<TaskId, Vec<doors_macros2::backtrace::location::Location>> =
                &mut a;
            if let Some(c) = b.get_mut(&t) {
                //crate::VGA.print_str(&alloc::format!("Popping {:?}\r\n", td));
                c.pop_if(|el| *el == td);
            }
        }
    }

    /// Print all of the task locations
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn print_locations(&self) {
        let p = self.task_data.sync_lock();
        crate::VGA.print_str("ASYNC TASK DUMP FOLLOWS\r\n");
        for data in p.iter() {
            crate::VGA.print_str(&alloc::format!("{:?}\r\n", data));
        }
        crate::VGA.print_str("ASYNC TASK DUMP PRECEDES\r\n");
    }

    /// Spawn a new async task
    pub fn spawn<F: Future<Output = ()> + Send + 'static>(&self, task: F) -> Result<(), ()> {
        let mut e = self.local_tasks.sync_lock();
        let task = AsyncTask::new(task);
        let id = task.id;
        if e.insert(id, task).is_some() {
            return Err(());
        }
        Ok(())
    }
}

/// Get the currently running async task id
#[cfg_attr(feature = "backtrace", doors_macros::framed)]
pub async fn get_current_task_id() -> Option<TaskId> {
    crate::kernel::EXECUTOR
        .read()
        .as_ref()
        .unwrap()
        .get_current_task_id()
        .await
}

#[cfg(feature = "backtrace")]
/// Register location data for a task
pub async fn register_location(td: doors_macros2::backtrace::location::Location) {
    let e = crate::kernel::EXECUTOR.read();
    let e = e.as_ref().unwrap();
    e.register_task_location(td).await
}

#[cfg(feature = "backtrace")]
/// Register location data for a task
pub async fn unregister_location(td: doors_macros2::backtrace::location::Location) {
    let e = crate::kernel::EXECUTOR.read();
    let e = e.as_ref().unwrap();
    e.unregister_task_location(td).await
}

/// Spawn a new async task
pub fn spawn<F: Future<Output = ()> + Send + 'static>(task: F) -> Result<(), ()> {
    crate::kernel::EXECUTOR.read().as_ref().unwrap().spawn(task)
}

/// Print all of the task locations
pub async fn print_locations() {
    crate::kernel::EXECUTOR
        .read()
        .as_ref()
        .unwrap()
        .print_locations()
        .await;
}

/// A dummy future that is always done
pub struct DummyFuture {}

impl core::future::Future for DummyFuture {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(())
    }
}

/// Returns a dummy future that is always done
pub fn dummy_future() -> DummyFuture {
    DummyFuture {}
}
