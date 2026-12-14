//! Code common to regular kernel and kernel test code

#[path = "executor/mod.rs"]
pub mod executor;
use core::{
    cell::UnsafeCell,
    fmt,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::Waker,
};

/// Do nothing
#[cfg(target_arch = "x86")]
pub fn nop() {
    unsafe { core::arch::asm!("nop;") };
}

/// Do nothing
#[cfg(target_arch = "x86_64")]
pub fn nop() {
    x86_64::instructions::nop();
}

/// Do nothing
#[cfg(target_arch = "arm")]
pub fn nop() {
    unsafe { core::arch::asm!("nop") };
}

/// Code to idle the system
#[cfg(target_arch = "x86_64")]
pub fn idle() {
    x86_64::instructions::hlt();
}

/// Code to idle the system
#[cfg(target_arch = "x86")]
pub fn idle() {
    unsafe { x86::halt() };
}

/// Code to idle the system
#[cfg(target_arch = "arm")]
pub fn idle() {
    unsafe { core::arch::asm!("wfi", options(nomem, preserves_flags)) };
}

/// Code to conditionally idle the system based on a closure.
///
/// The caller's interrupt state comes back unchanged: the mask is put back the way it was found and
/// never simply set, so this is safe to call from inside a section that has deliberately closed
/// interrupts, on the same rule as
/// [crate::kernel::SystemTrait::disable_interrupts_for]. A section that enabled on exit would hand a
/// pending interrupt a window inside that outer section, which is how the serial guard used to reopen
/// interrupts at an arbitrary point in someone else's critical section.
///
/// The check and the halt must not be separated by any point at which an interrupt can be taken,
/// because a wake-up raised there is missed until some later interrupt arrives. That is closed by
/// masking before `f` runs and then reopening the flag and halting as one operation. Note that
/// [crate::kernel::SystemTrait::disable_interrupts_for] cannot be used to wrap `f` for this: it
/// restores the flag before returning, which reopens exactly the gap between the check and the halt.
#[cfg(target_arch = "arm")]
pub fn idle_if(mut f: impl FnMut() -> bool) {
    // On cortex-m a pending enabled interrupt wakes a wfi even with PRIMASK set, so the mask does not
    // have to be held across the halt to avoid losing a wake-up. It is closed only for a caller that
    // had it open, and only to make the check below uninterrupted; a caller that arrived masked is
    // left masked and still wakes. Its wake-up window is however not closed, because nothing can be
    // closed there without changing the state that caller asked to keep.
    let open = interrupt_state_saved_and_masked();
    if f() {
        unsafe { core::arch::asm!("wfi", options(nomem, preserves_flags)) };
    }
    if open {
        crate::SYSTEM.read().enable_interrupts();
    }
}

/// Code to conditionally idle the system based on a closure.
///
/// The contract is the same on every architecture and is documented on the arm version above.
#[cfg(target_arch = "x86_64")]
pub fn idle_if(mut f: impl FnMut() -> bool) {
    if !interrupt_state_saved_and_masked() {
        // Halting with the flag closed would sleep until an NMI, and opening the flag is not this
        // function's to do, so a caller that arrived masked is not idled at all.
        return;
    }
    if f() {
        x86_64::instructions::interrupts::enable_and_hlt();
    } else {
        crate::SYSTEM.read().enable_interrupts();
    }
}

/// Code to conditionally idle the system based on a closure.
///
/// The contract is the same on every architecture and is documented on the arm version above.
#[cfg(target_arch = "x86")]
pub fn idle_if(mut f: impl FnMut() -> bool) {
    if !interrupt_state_saved_and_masked() {
        // Halting with the flag closed would sleep until an NMI, and opening the flag is not this
        // function's to do, so a caller that arrived masked is not idled at all.
        return;
    }
    if f() {
        // Opening the interrupt flag and halting in one asm block, so that nothing can be scheduled
        // between them. The flag opens at the `sti`, so if anything at all executed before the `hlt`,
        // an interrupt taken in that gap could raise the very wake-up `f` has just tested absent, and
        // the halt would then sleep with work on the run queue until some other interrupt arrived. The
        // STI shadow is what makes even the adjacent pair correct: a pending interrupt is not
        // recognised until after `hlt` has been fetched, so it wakes the halt again at once rather than
        // being lost. This is the sequence `x86_64::instructions::interrupts::enable_and_hlt` emits,
        // which is why the 64-bit version above needs no local asm; the `x86` crate has no equivalent.
        // It is a guarantee rather than an observed fix here: as two separate statements the pair still
        // came out adjacent, because an `asm!("sti")` with no `nomem` is a compiler memory barrier.
        unsafe {
            core::arch::asm!("sti; hlt", options(nomem, nostack));
        }
    } else {
        crate::SYSTEM.read().enable_interrupts();
    }
}

/// Report whether interrupts were open, and close them if they were.
///
/// Returns what the state was, which the caller owes a matching
/// [crate::kernel::SystemTrait::enable_interrupts] for when it reports true. The guard on
/// [crate::SYSTEM] is dropped here rather than handed back: it is a spin lock, and holding it across
/// a halt would keep any writer waiting for the whole of the idle.
///
/// Reading the flag and masking it do not have to be one step. An interrupt taken between the two
/// runs and is retired through its own frame with the flag as it was, so what is returned here still
/// describes the calling context.
fn interrupt_state_saved_and_masked() -> bool {
    let sys = crate::SYSTEM.read();
    let open = sys.interrupts_enabled();
    if open {
        sys.disable_interrupts();
    }
    open
}

/// This trait is implemented for things safe to use in an interrupt context
pub auto trait Interrupt {}

/// This is a marker type that is safe to use in interrupt contexts
pub struct SafeForInterrupts;

impl Interrupt for SafeForInterrupts {}

/// This is a marker type that is NOT safe to use in interrupt contexts
pub struct NotSafeForInterrupts;

impl !Interrupt for NotSafeForInterrupts {}

use alloc::{boxed::Box, vec::Vec};
use crossbeam::queue::ArrayQueue;
pub use executor::*;
use spin::RwLock;

/// The id for a task
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TaskId(usize);

impl Default for TaskId {
    fn default() -> Self {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(1);
        Self(NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed))
    }
}

impl TaskId {
    /// Get the value
    pub fn value(&self) -> usize {
        self.0
    }
}

impl From<core::num::NonZero<usize>> for TaskId {
    fn from(value: core::num::NonZero<usize>) -> Self {
        Self(value.get())
    }
}

/// A definition for an Arc. This allows traits to be defined for Arc.
pub struct Arc<T>(alloc::sync::Arc<T>);

/// The redefinition of Weak
pub struct Weak<T>(alloc::sync::Weak<T>);

impl<T> Interrupt for Arc<T> where T: Interrupt {}

impl<T> Interrupt for Box<T> where T: Interrupt + ?Sized {}

impl<T> Weak<T> {
    /// The redefinition of upgrade
    pub fn upgrade(&self) -> Option<Arc<T>> {
        self.0.upgrade().map(|a| Arc(a))
    }
}

impl<T> Clone for Weak<T> {
    fn clone(&self) -> Self {
        Weak(self.0.clone())
    }
}

impl<T> Deref for Arc<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.0.deref()
    }
}

impl<T> Clone for Arc<T> {
    fn clone(&self) -> Self {
        Arc(self.0.clone())
    }
}

impl<T> Arc<T> {
    /// Creates a new arc
    pub fn new(v: T) -> Self {
        Self(alloc::sync::Arc::new(v))
    }

    /// Downgrade to a weak pointer
    pub fn downgrade(this: &Self) -> Weak<T> {
        Weak(alloc::sync::Arc::downgrade(&this.0))
    }
}

use crate::kernel::{self, OwnedDevice, SystemTrait};

/// Get the address of the specified variable
pub fn address<T>(v: &T) -> usize {
    v as *const T as usize
}

/// The the address of a slice variable
pub fn slice_address<T>(v: &[T]) -> usize {
    v as *const [T] as *const T as usize
}

/// The trait that allows reading and writing to and from io ports
pub trait IoReadWrite<T> {
    /// Read data from the io port, with the proper size. It is advised that the address be properly aligned for the size of access being performed.
    fn port_read(&mut self) -> T;
    /// Write data to the io port, with the proper size. It is advised that the address be properly aligned for the size of access being performed.
    fn port_write(&mut self, val: T);
}

/// A wrapper that allows for traits to be implemented on an Arc<Mutex<A>>
pub struct LockedArc<A> {
    /// The arc with the contained object
    inner: alloc::sync::Arc<Locked<A>>,
}

impl<A> Clone for LockedArc<A> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<A> LockedArc<A> {
    /// Create a new locked arc object.
    pub fn new(inner: A) -> Self {
        Self {
            inner: alloc::sync::Arc::new(Locked::new(inner)),
        }
    }

    /// Lock the contained mutex, returning a protected instance of the contained object
    pub fn sync_lock(&self) -> MutexGuard<'_, A> {
        self.inner.sync_lock()
    }

    /// Attempt to lock the contained mutex without spinning. Used by interrupt handlers that
    /// share a lock with thread code that may be running on the interrupted context.
    pub fn try_sync_lock(&self) -> Option<MutexGuard<'_, A>> {
        self.inner.try_sync_lock()
    }

    /// Replace the contents of the protected instance with another instance of the thing
    pub fn replace(&self, r: A) {
        let mut s = self.inner.sync_lock();
        *s = r;
    }
}

/// A wrapper that allows for traits to be implemented on an Arc<Mutex<A>>
pub struct AsyncLockedArc<A> {
    /// The arc with the contained object
    inner: alloc::sync::Arc<AsyncLocked<A>>,
}

impl<A> Clone for AsyncLockedArc<A> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<A> AsyncLockedArc<A> {
    /// Create a new locked arc object.
    pub fn new(inner: A) -> Self {
        Self {
            inner: alloc::sync::Arc::new(AsyncLocked::new(inner)),
        }
    }

    /// Lock the contained mutex, returning a protected instance of the contained object
    pub fn sync_lock(&self) -> AsyncLockedMutexGuard<'_, A> {
        self.inner.sync_lock()
    }

    /// Lock the contained mutex asynchronously, returning a protected instance of the contained object
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn lock(&self) -> AsyncLockedMutexGuard<'_, A> {
        self.inner.lock().await
    }

    /// Replace the contents of the protected instance with another instance of the thing
    pub fn sync_replace(&self, r: A) {
        let mut s = self.inner.sync_lock();
        *s = r;
    }

    /// Replace the contents of the protected instance with another instance of the thing
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn replace(&self, r: A) {
        let mut s = self.inner.lock().await;
        *s = r;
    }
}

/// An async mutex
pub struct AsyncLocked<A: ?Sized> {
    /// The lock
    lock: AtomicBool,
    /// Wakers for the lock
    wakers: alloc::sync::Arc<crossbeam::queue::ArrayQueue<futures::task::Waker>>,
    /// The protected data
    data: UnsafeCell<A>,
}

/// The guard for the async mutex
pub struct AsyncLockedMutexGuard<'a, A: ?Sized> {
    /// The lock reference
    lock: &'a AtomicBool,
    /// The unlocked data
    data: *mut A,
    /// The wakers for the mutex
    wakers: alloc::sync::Arc<crossbeam::queue::ArrayQueue<futures::task::Waker>>,
    /// True when this guard was acquired synchronously. A synchronous acquisition spins, so it
    /// counts towards the preempt count of the holder; an asynchronous acquisition parks on a
    /// waker instead and may legitimately be held while the holder is not running.
    sync: bool,
}

unsafe impl<A: ?Sized + Send> Sync for AsyncLocked<A> {}
unsafe impl<A: ?Sized + Send> Send for AsyncLocked<A> {}

unsafe impl<A: ?Sized + Sync> Sync for AsyncLockedMutexGuard<'_, A> {}
unsafe impl<A: ?Sized + Send> Send for AsyncLockedMutexGuard<'_, A> {}

/// A struct for a future to lock the mutex
pub struct AsyncLockedMutexGuardFuture<'a, A> {
    /// The inner mutex
    inner: &'a AsyncLocked<A>,
}

impl<'a, A> core::future::Future for AsyncLockedMutexGuardFuture<'a, A> {
    type Output = AsyncLockedMutexGuard<'a, A>;
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        if self
            .inner
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::SeqCst)
            .is_ok()
        {
            return core::task::Poll::Ready(AsyncLockedMutexGuard {
                lock: &self.inner.lock,
                data: unsafe { &mut *self.inner.data.get() },
                wakers: self.inner.wakers.clone(),
                sync: false,
            });
        }
        // Register before looking at the lock a second time.
        //
        // The release path clears the lock and then empties the waker queue, so a waiter that
        // failed the acquire and registered afterwards could have its waker left in the queue by a
        // release that had already looked. Nothing is then obliged to empty the queue again: the
        // lock is free, the waiter is asleep, and if no other task happens to take the lock the
        // waiter never runs. On the console lock that strands whichever tasks were printing, which
        // stops the network receive loop along with them while the rest of the machine carries on.
        // Registered first, one of the two orders always holds: either the release sees this waker,
        // or the acquire below sees the lock the release just freed.
        register_waker(&self.inner.wakers, cx.waker());
        if self
            .inner
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::SeqCst)
            .is_ok()
        {
            return core::task::Poll::Ready(AsyncLockedMutexGuard {
                lock: &self.inner.lock,
                data: unsafe { &mut *self.inner.data.get() },
                wakers: self.inner.wakers.clone(),
                sync: false,
            });
        }
        core::task::Poll::Pending
    }
}

impl<A> AsyncLocked<A> {
    /// Construct a new Self
    pub fn new(data: A) -> Self {
        Self {
            lock: AtomicBool::new(false),
            wakers: alloc::sync::Arc::new(ArrayQueue::new(32)),
            data: UnsafeCell::new(data),
        }
    }

    /// Synchronously lock the mutex, spinning as necessary
    pub fn sync_lock(&self) -> AsyncLockedMutexGuard<'_, A> {
        loop {
            if self
                .lock
                .compare_exchange(false, true, Ordering::Acquire, Ordering::SeqCst)
                .is_ok()
            {
                PREEMPT_COUNT.fetch_add(1, Ordering::Relaxed);
                break AsyncLockedMutexGuard {
                    lock: &self.lock,
                    data: unsafe { &mut *self.data.get() },
                    wakers: self.wakers.clone(),
                    sync: true,
                };
            }
        }
    }

    /// Try to lock the mutex, returning the guard only if it is free.
    ///
    /// This is the variant for interrupt handlers. [Self::sync_lock] spins until it wins the lock,
    /// and the holder of the lock is an asynchronous task that cannot be scheduled until the
    /// interrupt returns, so spinning in a handler would hang the whole kernel.
    pub fn try_sync_lock(&self) -> Option<AsyncLockedMutexGuard<'_, A>> {
        if self
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::SeqCst)
            .is_ok()
        {
            PREEMPT_COUNT.fetch_add(1, Ordering::Relaxed);
            Some(AsyncLockedMutexGuard {
                lock: &self.lock,
                data: unsafe { &mut *self.data.get() },
                wakers: self.wakers.clone(),
                sync: true,
            })
        } else {
            None
        }
    }

    /// Lock the mutex, returning the guard
    pub fn lock(&self) -> AsyncLockedMutexGuardFuture<'_, A> {
        AsyncLockedMutexGuardFuture { inner: self }
    }

    /// Replace the contents of the protected instance with another instance of the thing
    pub fn replace(&self, r: A) {
        let mut s = self.sync_lock();
        *s = r;
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for AsyncLockedMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + fmt::Display> fmt::Display for AsyncLockedMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T: ?Sized> Deref for AsyncLockedMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // We know statically that only we are referencing data
        unsafe { &*self.data }
    }
}

impl<T: ?Sized> DerefMut for AsyncLockedMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // We know statically that only we are referencing data
        unsafe { &mut *self.data }
    }
}

impl<T: ?Sized> Drop for AsyncLockedMutexGuard<'_, T> {
    /// The dropping of the MutexGuard will release the lock it was created from.
    fn drop(&mut self) {
        if self.sync {
            PREEMPT_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
        self.lock.store(false, Ordering::SeqCst);
        while let Some(w) = self.wakers.pop() {
            w.wake();
        }
    }
}

/// The number of spin locks the currently running context holds. The scheduler refuses to
/// switch away from a context with a non-zero count: a descheduled spin lock holder can never
/// release the lock, and every spin waiter would wedge forever (one of those waiters is the
/// timer interrupt handler itself, which would take the whole system down with it).
static PREEMPT_COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The number of spin locks the current context is holding.
pub fn preempt_get() -> usize {
    PREEMPT_COUNT.load(Ordering::Relaxed)
}

/// Set the spin lock count of the current context. Only used when switching between contexts,
/// where the count must follow the context being restored.
pub fn preempt_set(count: usize) {
    PREEMPT_COUNT.store(count, Ordering::Relaxed);
}

/// How many interrupt handlers deep the currently running context is.
///
/// This counts hardware (and software) interrupt entries, so a non-zero value means the context is
/// part way through servicing an interrupt and has an acknowledgement outstanding at the interrupt
/// controller. Like [PREEMPT_COUNT] it belongs to the context, not to the processor, because a
/// context can be switched out part way through a handler.
static IN_IRQ: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// How many interrupt handlers this context is currently inside.
pub fn irq_depth() -> usize {
    IN_IRQ.load(Ordering::Relaxed)
}

/// Note that an interrupt handler has been entered.
pub fn irq_enter() {
    IN_IRQ.fetch_add(1, Ordering::Relaxed);
}

/// Note that an interrupt handler has been left.
pub fn irq_exit() {
    IN_IRQ.fetch_sub(1, Ordering::Relaxed);
}

/// Set the interrupt depth of the current context. Only used when switching between contexts.
pub fn irq_depth_set(count: usize) {
    IN_IRQ.store(count, Ordering::Relaxed);
}

/// The scheduler task id of the currently running context.
///
/// The scheduler keeps this inside the structure it guards, which cannot be reached from a trap
/// handler: the tick handler holds that guard while it switches, so a breakpoint anywhere in the
/// scheduling path would deadlock on it. The copy here exists to be read lock free.
static RUNNING_TASK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The id of the task currently running, or 0 when the scheduler has not recorded one.
pub fn running_task_id() -> usize {
    RUNNING_TASK.load(Ordering::Relaxed)
}

/// Record the id of the task that has just become the running one.
pub fn running_task_id_set(id: usize) {
    RUNNING_TASK.store(id, Ordering::Relaxed);
}

/// A wrapper structure that allows for a thing to be wrapped with a mutex.
pub struct Locked<A> {
    /// The lock for protecting the data
    lock: AtomicBool,
    /// The inner data
    inner: UnsafeCell<A>,
}

/// A blank nonsend structure
#[repr(C)]
#[allow(unused)]
struct PhantomNonSend;

impl !Send for PhantomNonSend {}
impl !Sync for PhantomNonSend {}
impl !Interrupt for PhantomNonSend {}

/// A mutex guard for the Locked structure
#[repr(C)]
pub struct MutexGuard<'a, T> {
    /// The inner mutex
    guard: &'a AtomicBool,
    /// The data
    data: *mut T,
}

impl<'a, T> MutexGuard<'a, T> {
    /// Unsafe destroy the lock and return the inner contents
    /// # Safety
    ///
    /// Be sure you know what you are doing!
    pub unsafe fn unsafe_destroy(self) -> *mut T {
        PREEMPT_COUNT.fetch_sub(1, Ordering::Relaxed);
        self.guard.store(false, Ordering::Release);
        let d = self.data;
        core::mem::forget(self);
        d
    }
}

impl<T> !Send for MutexGuard<'_, T> {}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        PREEMPT_COUNT.fetch_sub(1, Ordering::Relaxed);
        self.guard.store(false, Ordering::Release);
    }
}

unsafe impl<T> Send for Locked<T> {}
unsafe impl<T> Sync for Locked<T> {}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.data }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.data }
    }
}

impl<A> Locked<A> {
    /// Create a new protected thing
    pub const fn new(inner: A) -> Self {
        Locked {
            lock: AtomicBool::new(false),
            inner: UnsafeCell::new(inner),
        }
    }

    /// Lock the mutex and return a protected instance of the thing
    pub fn sync_lock(&self) -> MutexGuard<'_, A> {
        loop {
            if self
                .lock
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                PREEMPT_COUNT.fetch_add(1, Ordering::Relaxed);
                break MutexGuard {
                    guard: &self.lock,
                    data: unsafe { &mut *self.inner.get() },
                };
            }
            doors_macros::todo_item!("Do something with the thread scheduler here");
        }
    }

    /// Attempt to lock the mutex without spinning, returning None if it is currently held.
    /// Interrupt handlers that share a lock with thread code must use this instead of
    /// [`Locked::sync_lock`]; the interrupted thread may be the lock holder and can never
    /// release it while the handler spins.
    pub fn try_sync_lock(&self) -> Option<MutexGuard<'_, A>> {
        if self
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            PREEMPT_COUNT.fetch_add(1, Ordering::Relaxed);
            Some(MutexGuard {
                guard: &self.lock,
                data: unsafe { &mut *self.inner.get() },
            })
        } else {
            None
        }
    }

    /// Replace the contents of the protected instance with another instance of the thing
    pub fn replace(&self, r: A) {
        let mut s = self.sync_lock();
        *s = r;
    }
}

/// A fixed string type that allows for strings of up to 80 characters.
pub type FixedString = arraystring::ArrayString<arraystring::typenum::U80>;

/// The system manger for the kernel
pub static SYSTEM: RwLock<kernel::System> = RwLock::new(kernel::NullSystem::new_sys());

/// The main keyboard
pub static KEYBOARD: RwLock<Option<crate::modules::input::keyboard::Ps2>> = RwLock::new(None);

lazy_static::lazy_static! {
    /// The VGA instance used for x86 kernel printing
    pub static ref VGA: AsyncLockedArc<Option<crate::kernel::OwnedDevice<crate::TextDisplay>>> = AsyncLockedArc::new(None);
}

/// Temporary variable to enable extra kernel logging
pub static DEBUG_PRINT: AtomicBool = AtomicBool::new(false);

impl log::Log for AsyncLockedArc<Option<crate::TextDisplay>> {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let mut s = self.sync_lock();
        use crate::modules::video::TextDisplayTrait;
        if let Some(s) = s.as_mut() {
            s.print_str("LOG RECORD\r\n");
            s.print_str(&doors_macros2::fixed_string_format!("{}", record.level()));
            s.print_str(": ");
            let target = if !record.target().is_empty() {
                record.target()
            } else {
                record.module_path().unwrap_or_default()
            };
            s.print_str(target);
            s.print_str(&doors_macros2::fixed_string_format!("{}", record.args()));
            s.print_str("\r\n");
        } else {
            panic!();
        }
    }

    fn flush(&self) {}
}

impl AsyncLockedArc<Option<crate::kernel::OwnedDevice<crate::TextDisplay>>> {
    /// Stop any async processing for the device if necessary
    pub fn stop_async(&self) {
        let mut v = self.sync_lock();
        let vga = v.as_mut();
        if let core::option::Option::Some(vga) = vga {
            use crate::modules::video::TextDisplayTrait;
            vga.stop_async();
        }
    }

    /// Use this function for prints that should be together, but require multiple print calls
    pub fn print_with_closure<F>(&self, a: F)
    where
        F: FnOnce(&mut OwnedDevice<crate::TextDisplay>),
    {
        let mut v = self.sync_lock();
        let vga = v.as_mut();
        if let Some(vga) = vga {
            a(vga);
        }
    }

    /// Use this function for prints that should be together, but require multiple print calls
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn print_with_async_closure<F>(&self, a: F)
    where
        F: AsyncFnOnce(&mut OwnedDevice<crate::TextDisplay>) -> (),
    {
        let mut v = self.lock().await;
        let vga = v.as_mut();
        if let Some(vga) = vga {
            a(vga).await;
        }
    }

    /// Print a fixed string. This is intended to be used in panic type situations.
    pub fn print_fixed_str(&self, a: FixedString) {
        let mut v = self.sync_lock();
        let vga = v.as_mut();
        if let core::option::Option::Some(vga) = vga {
            use crate::modules::video::TextDisplayTrait;
            vga.print_str(a.as_str());
        }
    }

    /// Print a string. This is intended to be used in panic type situations.
    pub fn print_str(&self, a: &str) {
        let mut v = self.sync_lock();
        let vga = v.as_mut();
        if let core::option::Option::Some(vga) = vga {
            use crate::modules::video::TextDisplayTrait;
            vga.print_str(a);
        }
    }

    /// Print a string reference, asynchronously
    pub async fn print_str_async(&self, a: &str) {
        let mut v = self.lock().await;
        let vga = v.as_mut();
        if let core::option::Option::Some(vga) = vga {
            use crate::modules::video::TextDisplayTrait;
            vga.print_str_async(a).await;
        }
    }

    /// Flush all output
    pub fn sync_flush(&self) {
        let mut v = self.sync_lock();
        let vga = v.as_mut();
        if let core::option::Option::Some(vga) = vga {
            use crate::modules::video::TextDisplayTrait;
            vga.sync_flush();
        }
    }
}

/// How many device critical sections are currently masked against each irq line.
///
/// One interrupt line guards several items of the same device: the register space, the descriptor
/// rings, and each end of a packet stream are all guarded by the irq of the device, and two
/// devices can share a line as well. Masking the line without counting meant that releasing the
/// inner of two overlapping guards re-enabled interrupts while the other guard was still inside
/// its critical section, which lets the device interrupt handler run against data its holder is
/// writing. The line is therefore only released once the last guard on it is gone.
static IRQ_MASK_DEPTH: [core::sync::atomic::AtomicUsize; 256] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; 256];

/// Mask an irq line for a device critical section, unless it is already masked for someone else.
fn irq_mask(irq: u8) {
    if IRQ_MASK_DEPTH[irq as usize].fetch_add(1, Ordering::SeqCst) == 0 {
        crate::SYSTEM.read().disable_irq(irq);
    }
}

/// End a device critical section, unmasking the line once no guard on it is left.
fn irq_unmask(irq: u8) {
    if IRQ_MASK_DEPTH[irq as usize].fetch_sub(1, Ordering::SeqCst) == 1 {
        crate::SYSTEM.read().enable_irq(irq);
    }
}

/// This is like [IrqGuarded], but for read only types (they don't need a mutex).
#[derive(Clone)]
pub struct IrqGuardedSimple<T> {
    /// The guard value
    value: IrqGuardedInner,
    /// The item being guarded
    inner: T,
}

impl<T> IrqGuardedSimple<T> {
    /// Construct a new self.
    /// #Arguments
    /// * inner: The data to protect
    /// * common: A reference to the IrqGuardedInner struct already created
    pub fn new(inner: T, common: &IrqGuardedInner) -> Self {
        Self {
            value: common.clone(),
            inner,
        }
    }

    /// Use the inner value from a non-interrupt context
    pub fn access(&self) -> IrqGuardedSimpleUse<'_, T, NotSafeForInterrupts> {
        // Only mask when interrupts are actually open, and remember that this guard was the one
        // that closed them. A guard that enabled on exit no matter what it found on entry would
        // reopen interrupts inside an outer critical section that had deliberately closed them.
        let mut restore_interrupts = false;
        if self.value.disable_all_interrupts {
            restore_interrupts = crate::SYSTEM.read().interrupts_enabled();
            if restore_interrupts {
                crate::SYSTEM.read().disable_interrupts();
            }
        }
        if self.value.disable_irq {
            for i in self.value.irqnums.iter() {
                irq_mask(i);
            }
        }
        for i in self.value.irqnums.iter() {
            (self.value.lock)(i);
        }
        IrqGuardedSimpleUse {
            r: &self.value,
            val: &self.inner,
            enable_interrupts: restore_interrupts,
            enable_irq: self.value.disable_irq,
            _phantom: PhantomData,
        }
    }

    /// Use the inner value from an interrupt context
    pub fn interrupt_access(&self) -> IrqGuardedSimpleUse<'_, T, SafeForInterrupts> {
        IrqGuardedSimpleUse {
            r: &self.value,
            val: &self.inner,
            enable_interrupts: false,
            enable_irq: false,
            _phantom: PhantomData,
        }
    }
}

/// The usable instance of the [IrqGuardedSimple] struct.
pub struct IrqGuardedSimpleUse<'a, T, U> {
    /// The reference to the inner struct
    r: &'a IrqGuardedInner,
    /// The unlocked data
    val: &'a T,
    /// Indicates true when run outside an interrupt context
    enable_interrupts: bool,
    /// Indicates that irqs should be enabled
    enable_irq: bool,
    /// phantom
    _phantom: PhantomData<U>,
}

impl<'a, T, U> !Send for IrqGuardedSimpleUse<'a, T, U> {}

impl<'a, T, U> Deref for IrqGuardedSimpleUse<'a, T, U> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.val
    }
}

impl<'a, T, U> Drop for IrqGuardedSimpleUse<'a, T, U> {
    fn drop(&mut self) {
        for i in self.r.irqnums.iter() {
            (self.r.unlock)(i);
        }
        // The two axes are independent and must stay that way. Releasing the irq line belongs to
        // `enable_irq`, which records whether this guard took the mask depth; restoring the
        // interrupt flag belongs to `enable_interrupts`, which records whether this guard closed
        // them. Nesting the unmask inside the flag test leaks one depth count for every guard taken
        // while interrupts were already off - which is every guard taken inside an interrupt handler -
        // and the line then stays masked for good. That is how the hpet comparator line ended up
        // masked with a depth of 8 and every async timer sleep stopped waking.
        if self.enable_irq {
            for i in self.r.irqnums.iter() {
                irq_unmask(i);
            }
        }
        if self.enable_interrupts && self.r.disable_all_interrupts {
            crate::SYSTEM.read().enable_interrupts();
        }
    }
}

/// A wrapper around a structure that should be guarded by disabling interrupts.
/// This is intended to be used on structures that need a mutex in addition to irq protection.
pub struct IrqGuarded<T> {
    /// The guard value
    value: IrqGuardedInner,
    /// The item being guarded
    inner: AsyncLocked<T>,
}

/// Holds a number of irq numbers, for a small number of irqs, this eliminates a memory allocation
#[derive(Clone)]
pub enum IrqNumbers {
    /// No irqs at all
    None,
    /// One irq
    Only1(u8),
    /// Two irq
    Only2([u8; 2]),
    /// Three irq
    Only3([u8; 3]),
    /// Four irq
    Only4([u8; 4]),
    /// Arbitrarily many irq
    Many(Vec<u8>),
}

impl IrqNumbers {
    /// Get an iterator
    pub fn iter(&self) -> IrqNumbersIter<'_> {
        IrqNumbersIter {
            index: 0,
            numbers: self,
        }
    }
}

/// Verifies that a IrqNumbers is the correct size
const _IRQ_NUMBERS_SPACE_CHECKER: [u8; core::mem::size_of::<Vec<u8>>()] =
    [0; core::mem::size_of::<IrqNumbers>()];

/// An iterator over irq numbers
pub struct IrqNumbersIter<'a> {
    /// The index of iteration
    index: u8,
    /// The actual numbers
    numbers: &'a IrqNumbers,
}

impl<'a> Iterator for IrqNumbersIter<'a> {
    type Item = u8;
    fn next(&mut self) -> Option<Self::Item> {
        let val = match self.numbers {
            IrqNumbers::None => None,
            IrqNumbers::Only1(a) => {
                if self.index == 0 {
                    Some(*a)
                } else {
                    None
                }
            }
            IrqNumbers::Only2(a) => {
                let i = self.index;
                a.get(i as usize).copied()
            }
            IrqNumbers::Only3(a) => {
                let i = self.index;
                a.get(i as usize).copied()
            }
            IrqNumbers::Only4(a) => {
                let i = self.index;
                a.get(i as usize).copied()
            }
            IrqNumbers::Many(items) => {
                let i = self.index;
                items.get(i as usize).copied()
            }
        };
        self.index += 1;
        val
    }
}

/// The inner information for an [IrqGuarded] structure
#[derive(Clone)]
pub struct IrqGuardedInner {
    /// The irq number used to guard the item
    irqnums: IrqNumbers,
    /// The unlock function
    unlock: Arc<Box<dyn Fn(u8) + Send + Sync>>,
    /// The lock function
    lock: Arc<Box<dyn Fn(u8) + Send + Sync>>,
    /// True when all interrupts should be disabled
    disable_all_interrupts: bool,
    /// Indicates when the irq should be enable and disabled
    disable_irq: bool,
}

impl IrqGuardedInner {
    /// Construct a new self.
    /// #Arguments
    /// * disable_all_interrupts: Set to true when all interrupts should be disabled to protect the data
    /// * lock: The device specific function to disable the desired interrupt for what is being protected
    /// * unlock: The opposite of lock
    pub fn new(
        irqnums: IrqNumbers,
        disable_all_interrupts: bool,
        disable_irq: bool,
        lock: impl Fn(u8) + Send + Sync + 'static,
        unlock: impl Fn(u8) + Send + Sync + 'static,
    ) -> Self {
        Self {
            irqnums,
            unlock: Arc::new(Box::new(unlock)),
            lock: Arc::new(Box::new(lock)),
            disable_all_interrupts,
            disable_irq,
        }
    }
}

impl Interrupt for IrqGuardedInner {}

impl<T> IrqGuarded<T> {
    /// Construct a new self.
    /// #Arguments
    /// * disable_all_interrupts: Set to true when all interrupts should be disabled to protect the data
    /// * inner: The data to protect
    /// * lock: The device specific function to disable the desired interrupt for what is being protected
    /// * unlock: The opposite of lock
    pub fn new(inner: T, common: &IrqGuardedInner) -> Self {
        Self {
            value: common.clone(),
            inner: AsyncLocked::new(inner),
        }
    }

    /// Return the irq number for the user
    pub fn irqs(&self) -> IrqNumbersIter<'_> {
        self.value.irqnums.iter()
    }

    /// Use the inner value from a non-interrupt context
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    pub async fn access(&self) -> IrqGuardedUse<'_, T, NotSafeForInterrupts> {
        // The system guard is not held across the masking below: a read guard taken here would
        // still be held while the masking takes its own, and a recursive read deadlocks whenever a
        // writer is queued in between. It is not held over the await either, which would keep it
        // locked while this task is not even running.
        let mut restore_interrupts = false;
        if self.value.disable_all_interrupts {
            restore_interrupts = crate::SYSTEM.read().interrupts_enabled();
            if restore_interrupts {
                crate::SYSTEM.read().disable_interrupts();
            }
        }
        if self.value.disable_irq {
            for i in self.irqs() {
                irq_mask(i);
            }
        }
        for i in self.irqs() {
            (self.value.lock)(i);
        }
        IrqGuardedUse {
            r: &self.value,
            val: Some(self.inner.lock().await),
            enable_interrupts: restore_interrupts,
            enable_irq: self.value.disable_irq,
            _phantom: PhantomData,
        }
    }

    /// Use the inner value from a synchronous non-interrupt context
    pub fn sync_access(&self) -> IrqGuardedUse<'_, T, NotSafeForInterrupts> {
        // Save and restore rather than enable: see [IrqGuardedSimple::access].
        let mut restore_interrupts = false;
        if self.value.disable_all_interrupts {
            restore_interrupts = crate::SYSTEM.read().interrupts_enabled();
            if restore_interrupts {
                crate::SYSTEM.read().disable_interrupts();
            }
        }
        // The matching unmask in the drop of the guard only happens when `disable_irq` is set, so
        // masking must be gated on the same flag.
        if self.value.disable_irq {
            for i in self.irqs() {
                irq_mask(i);
            }
        }
        for i in self.irqs() {
            (self.value.lock)(i);
        }
        IrqGuardedUse {
            r: &self.value,
            val: Some(self.inner.sync_lock()),
            enable_interrupts: restore_interrupts,
            enable_irq: self.value.disable_irq,
            _phantom: PhantomData,
        }
    }

    /// Use the inner value from an interrupt context
    pub fn interrupt_access(&self) -> IrqGuardedUse<'_, T, SafeForInterrupts> {
        IrqGuardedUse {
            r: &self.value,
            val: Some(self.inner.sync_lock()),
            enable_interrupts: false,
            enable_irq: false,
            _phantom: PhantomData,
        }
    }

    /// Use the inner value from an interrupt context, or return `None` if an asynchronous user
    /// currently holds the guard.
    ///
    /// An interrupt handler must use this rather than [Self::interrupt_access] whenever the data
    /// can also be reached from a task: [AsyncLocked::sync_lock] spins, and the task that holds
    /// the guard cannot run until the handler returns.
    pub fn interrupt_try_access(&self) -> Option<IrqGuardedUse<'_, T, SafeForInterrupts>> {
        Some(IrqGuardedUse {
            r: &self.value,
            val: Some(self.inner.try_sync_lock()?),
            enable_interrupts: false,
            enable_irq: false,
            _phantom: PhantomData,
        })
    }
}

/// The usable instance of the [IrqGuarded] struct.
pub struct IrqGuardedUse<'a, T, U> {
    /// The reference to the inner struct
    r: &'a IrqGuardedInner,
    /// The unlocked data
    val: Option<AsyncLockedMutexGuard<'a, T>>,
    /// Indicates true when run outside an interrupt context
    enable_interrupts: bool,
    /// Indicates that irqs should be enabled
    enable_irq: bool,
    /// phantom
    _phantom: PhantomData<U>,
}

impl<'a, T, U> Deref for IrqGuardedUse<'a, T, U> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.val.as_ref().unwrap().deref()
    }
}

impl<'a, T, U> DerefMut for IrqGuardedUse<'a, T, U> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.val.as_mut().unwrap().deref_mut()
    }
}

impl<'a, T, U> Drop for IrqGuardedUse<'a, T, U> {
    fn drop(&mut self) {
        {
            self.val.take();
        }
        for i in self.r.irqnums.iter() {
            (self.r.unlock)(i);
        }
        // See the note on the other drop: the line release is its own axis and must not be gated on
        // the interrupt flag, or every guard taken with interrupts already off leaks a mask depth
        // and masks the line for good.
        if self.enable_irq {
            for i in self.r.irqnums.iter() {
                irq_unmask(i);
            }
        }
        if self.enable_interrupts && self.r.disable_all_interrupts {
            crate::SYSTEM.read().enable_interrupts();
        }
    }
}

/// The reader for a one way stream
pub struct IrqStreamReader<T> {
    /// The data queue for the stream
    queue: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<T>>>,
    /// The wakers for readers waiting for an element
    wakers: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<Waker>>>,
    /// The wakers for writers waiting for room in the queue
    write_wakers: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<Waker>>>,
}

impl<T> IrqStreamReader<T> {
    /// Get an element synchronously
    pub fn get_next(&self) -> Option<T> {
        let item = self.queue.access().pop();
        if item.is_some() {
            self.wake_writer();
        }
        item
    }

    /// Resume one writer that parked because the queue was full.
    ///
    /// Taking an element is the only thing that creates room, so every successful pop has to do
    /// this. The write wakers are a queue of their own because the reader wakers are drained by
    /// writers: parking a writer there would mean nothing could ever wake it, which is how a full
    /// queue used to strand the network receive task permanently.
    fn wake_writer(&self) {
        let waker = self.write_wakers.access().pop();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

/// Register `waker` with `queue`, waking rather than discarding anything displaced to make room.
///
/// A waiter is polled repeatedly - being woken is how it comes back to look again - so an entry is
/// already in the queue for it most of the time, and a displaced entry that would wake the same task
/// as the one being added is not something owed a wakeup: the copies still in the queue cover it.
/// Waking it instead makes the queue feed itself: registering wakes a waiter, which registers, which
/// displaces and wakes, at the speed of the executor rather than the speed of the events. The run
/// queue fills, its pushes start failing, and a failed push is a wake-up lost for good - which
/// strands whichever task was waiting for it.
fn register_waker(
    queue: &crossbeam::queue::ArrayQueue<futures::task::Waker>,
    waker: &futures::task::Waker,
) {
    if queue.push(waker.clone()).is_err() {
        if let Some(old) = queue.pop() {
            if !old.will_wake(waker) {
                old.wake();
            }
        }
        let _ = queue.push(waker.clone());
    }
}

impl<T> futures::Stream for &IrqStreamReader<T> {
    type Item = T;
    fn poll_next(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        if let Some(b) = self.queue.access().pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        // Registering before the queue is looked at a second time closes the window in which a
        // producer could fill the queue, find no waker here, and never announce the element again:
        // the reader would be left asleep on a queue that is not empty. Registered first, one of the
        // two orders always holds - either the producer sees this waker, or the second look below
        // sees the element the producer left behind.
        register_waker(&self.wakers.access(), cx.waker());
        if let Some(b) = self.queue.access().pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        core::task::Poll::Pending
    }
}

impl<T> futures::Stream for IrqStreamReader<T> {
    type Item = T;
    fn poll_next(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        if let Some(b) = self.queue.access().pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        // See the note in the `&IrqStreamReader` implementation of this method: register, then
        // look again, so that a producer cannot slip an element in between the two.
        register_waker(&self.wakers.access(), cx.waker());
        if let Some(b) = self.queue.access().pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        core::task::Poll::Pending
    }
}

/// Used for writing data to a OneWayStream
pub struct IrqWriteElement<T> {
    /// The item to write
    stuff: Option<T>,
    /// The data queue for the stream
    queue: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<T>>>,
    /// The wakers for readers waiting for an element
    wakers: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<Waker>>>,
    /// The wakers for writers waiting for room in the queue
    write_wakers: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<Waker>>>,
}

impl<T: Unpin> core::future::Future for IrqWriteElement<T> {
    type Output = ();
    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        let Some(t) = self.stuff.take() else {
            return core::task::Poll::Pending;
        };
        // The value is taken out before the push, because another producer can fill the queue
        // between a fullness check and the push itself. Putting it back and parking is what makes
        // that race a retry rather than a lost element.
        //
        // The result is bound before it is matched on so that the guard of the queue is dropped
        // with the statement: guarding another structure inside the arms would nest the two, and
        // the inner one would unmask the interrupt while the outer section still expects it off.
        let result = self.queue.access().push(t);
        let t = match result {
            Ok(()) => {
                while let Some(w) = self.wakers.interrupt_access().pop() {
                    w.wake();
                }
                return core::task::Poll::Ready(());
            }
            Err(t) => t,
        };
        self.stuff = Some(t);
        register_waker(&self.write_wakers.access(), cx.waker());
        // Registering before the second attempt is what makes this correct rather than merely
        // optimistic: the reader makes room and then empties the write-waker queue, so a writer
        // that parked after that emptying would sleep on a queue that has room, and nothing else
        // is obliged to wake it. Either the reader sees the waker registered above, or this second
        // push takes the room the reader just freed. The guards are bound and dropped statement by
        // statement, as above, so no two of them are ever held at once.
        let Some(t) = self.stuff.take() else {
            return core::task::Poll::Pending;
        };
        let retry = self.queue.access().push(t);
        match retry {
            Ok(()) => {
                while let Some(w) = self.wakers.interrupt_access().pop() {
                    w.wake();
                }
                core::task::Poll::Ready(())
            }
            Err(t) => {
                self.stuff = Some(t);
                core::task::Poll::Pending
            }
        }
    }
}

/// The writer for a one way stream
pub struct IrqStreamWriter<T> {
    /// The data queue for the stream
    queue: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<T>>>,
    /// The wakers for readers waiting for an element
    wakers: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<Waker>>>,
    /// The wakers for writers waiting for room in the queue
    write_wakers: Arc<IrqGuardedSimple<crossbeam::queue::ArrayQueue<Waker>>>,
}

impl<T> Clone for IrqStreamWriter<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            wakers: self.wakers.clone(),
            write_wakers: self.write_wakers.clone(),
        }
    }
}

impl<T> IrqStreamWriter<T> {
    /// Add an element to the stream from an interrupt handler
    pub fn push_interrupt(&self, item: T) -> Result<(), ()> {
        self.queue.interrupt_access().push(item).map_err(|_| ())?;
        while let Some(w) = self.wakers.interrupt_access().pop() {
            w.wake();
        }
        Ok(())
    }

    /// Add an element to the stream without waiting for room.
    ///
    /// The element is handed back when the queue is full. A code path that serves every user of a
    /// device, like the network receive loop, cannot stop to wait on one slow consumer: the queue
    /// is a buffer, not a promise, and dropping is the only option that keeps the others running.
    pub fn try_write(&self, val: T) -> Result<(), T> {
        let result = self.queue.access().push(val);
        if result.is_ok() {
            while let Some(w) = self.wakers.access().pop() {
                w.wake();
            }
        }
        result
    }

    /// Add an element to the stream from a sync context
    pub fn write_sync<'a>(&'a self, val: T) {
        loop {
            let q = self.queue.access().is_full();
            if !q {
                let _ = self.queue.access().push(val);
                break;
            }
        }
        while let Some(w) = self.wakers.interrupt_access().pop() {
            w.wake();
        }
    }

    /// Add an element to the stream from an async context
    pub fn write<'a>(&'a self, val: T) -> IrqWriteElement<T> {
        IrqWriteElement {
            stuff: Some(val),
            queue: self.queue.clone(),
            wakers: self.wakers.clone(),
            write_wakers: self.write_wakers.clone(),
        }
    }
}

/// Construct a new stream for use in irq handlers
pub fn new_irq_stream<T>(
    inner: &IrqGuardedInner,
    queue_size: usize,
    num_wakers: usize,
) -> (IrqStreamReader<T>, IrqStreamWriter<T>) {
    let queue = Arc::new(IrqGuardedSimple::new(
        crossbeam::queue::ArrayQueue::new(queue_size),
        inner,
    ));
    let wakers = Arc::new(IrqGuardedSimple::new(
        crossbeam::queue::ArrayQueue::new(num_wakers),
        inner,
    ));
    let write_wakers = Arc::new(IrqGuardedSimple::new(
        crossbeam::queue::ArrayQueue::new(num_wakers),
        inner,
    ));
    (
        IrqStreamReader {
            queue: queue.clone(),
            wakers: wakers.clone(),
            write_wakers: write_wakers.clone(),
        },
        IrqStreamWriter {
            queue: queue.clone(),
            wakers: wakers.clone(),
            write_wakers,
        },
    )
}

/// Used for writing data to a OneWayStream
pub struct StreamWriteElement<T> {
    /// The item to write
    stuff: Option<T>,
    /// The data queue for the stream
    queue: Arc<crossbeam::queue::ArrayQueue<T>>,
    /// The wakers for readers waiting for an element
    wakers: Arc<crossbeam::queue::ArrayQueue<Waker>>,
    /// The wakers for writers waiting for room in the queue
    write_wakers: Arc<crossbeam::queue::ArrayQueue<Waker>>,
}

impl<T: Unpin> core::future::Future for StreamWriteElement<T> {
    type Output = ();
    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Self::Output> {
        let Some(t) = self.stuff.take() else {
            return core::task::Poll::Pending;
        };
        // See the note in [IrqWriteElement] for why the element is taken out before the push.
        let result = self.queue.push(t);
        match result {
            Ok(()) => {
                // A reader sleeping on an empty queue is only told about the element by this
                // wakeup. Without it a datagram sits in the queue until something else writes,
                // which is indistinguishable from the packet never having arrived.
                while let Some(w) = self.wakers.pop() {
                    w.wake();
                }
                core::task::Poll::Ready(())
            }
            Err(t) => {
                self.stuff = Some(t);
                register_waker(&self.write_wakers, cx.waker());
                // The writer takes an element and then empties the write-waker queue, so a writer
                // that found no room and registered afterwards could be left asleep with room in
                // the queue and no one obliged to look again. Registered first, either the reader
                // wakes this writer or the retry below takes the room the reader just made. A
                // stalled writer is a stalled transmission, which is how a connection hangs.
                let Some(t) = self.stuff.take() else {
                    return core::task::Poll::Pending;
                };
                match self.queue.push(t) {
                    Ok(()) => {
                        while let Some(w) = self.wakers.pop() {
                            w.wake();
                        }
                        core::task::Poll::Ready(())
                    }
                    Err(t) => {
                        self.stuff = Some(t);
                        core::task::Poll::Pending
                    }
                }
            }
        }
    }
}

/// The writer for a one way stream
pub struct StreamWriter<T> {
    /// The data queue for the stream
    queue: Arc<crossbeam::queue::ArrayQueue<T>>,
    /// The wakers for readers waiting for an element
    wakers: Arc<crossbeam::queue::ArrayQueue<Waker>>,
    /// The wakers for writers waiting for room in the queue
    write_wakers: Arc<crossbeam::queue::ArrayQueue<Waker>>,
    /// the marker for no interrupts
    _marker: NotSafeForInterrupts,
}

impl<T> Clone for StreamWriter<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            wakers: self.wakers.clone(),
            write_wakers: self.write_wakers.clone(),
            _marker: NotSafeForInterrupts,
        }
    }
}

impl<T> StreamWriter<T> {
    /// Add an element to the stream from an interrupt handler
    pub fn push_interrupt(&self, item: T) -> Result<(), ()> {
        self.queue.push(item).map_err(|_| ())?;
        while let Some(w) = self.wakers.pop() {
            w.wake();
        }
        Ok(())
    }

    /// Add an element to the stream without waiting for room.
    ///
    /// The element is handed back when the queue is full. This is the delivery method for a path
    /// that serves every user of the queue at once, like udp reception, where waiting for one
    /// slow reader would stop every other port being served.
    pub fn try_write(&self, val: T) -> Result<(), T> {
        let result = self.queue.push(val);
        if result.is_ok() {
            while let Some(w) = self.wakers.pop() {
                w.wake();
            }
        }
        result
    }

    /// Add an element to the stream from a sync context
    pub fn write_sync<'a>(&'a self, val: T) {
        let mut val = self.queue.push(val).err();
        while let Some(v) = val.take() {
            val = self.queue.push(v).err();
        }
        while let Some(w) = self.wakers.pop() {
            w.wake();
        }
    }

    /// Add an element to the stream from an async context, waiting for room if there is none.
    ///
    /// This is deliberately not an `async fn`: the value is pushed by polling the returned
    /// element, and an `async fn` here makes `write(val).await` construct that element, take no
    /// step into it, and drop it, so nothing is ever written.
    pub fn write<'a>(&'a self, val: T) -> StreamWriteElement<T> {
        StreamWriteElement {
            stuff: Some(val),
            queue: self.queue.clone(),
            wakers: self.wakers.clone(),
            write_wakers: self.write_wakers.clone(),
        }
    }
}

/// The reader for a one way stream
pub struct StreamReader<T> {
    /// The data queue for the stream
    queue: Arc<crossbeam::queue::ArrayQueue<T>>,
    /// The wakers for readers waiting for an element
    wakers: Arc<crossbeam::queue::ArrayQueue<Waker>>,
    /// The wakers for writers waiting for room in the queue
    write_wakers: Arc<crossbeam::queue::ArrayQueue<Waker>>,
    /// the marker for no interrupts
    _marker: NotSafeForInterrupts,
}

impl<T> StreamReader<T> {
    /// Get an element synchronously
    pub fn get_next(&self) -> Option<T> {
        let item = self.queue.pop();
        if item.is_some() {
            self.wake_writer();
        }
        item
    }

    /// Resume one writer that parked because the queue was full.
    ///
    /// See [IrqStreamReader::wake_writer].
    fn wake_writer(&self) {
        if let Some(w) = self.write_wakers.pop() {
            w.wake();
        }
    }
}

impl<T> futures::Stream for &StreamReader<T> {
    type Item = T;
    fn poll_next(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        if let Some(b) = self.queue.pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        // Registered before the queue is looked at a second time, because a producer empties the
        // waker queue after it fills the item queue. Finding the queue empty and then registering
        // would let an element pushed in between be queued without announcing itself, and the
        // reader would sleep on a queue that is no longer empty. The connections of the tcp layer
        // park here, so a reader left asleep this way stalls a connection for good.
        register_waker(&self.wakers, cx.waker());
        if let Some(b) = self.queue.pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        core::task::Poll::Pending
    }
}

impl<T> futures::Stream for StreamReader<T> {
    type Item = T;
    fn poll_next(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<Self::Item>> {
        if let Some(b) = self.queue.pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        // See the note in the `&StreamReader` implementation of this method: register, then look
        // again, so that a producer cannot slip an element in between the two.
        register_waker(&self.wakers, cx.waker());
        if let Some(b) = self.queue.pop() {
            self.wake_writer();
            return core::task::Poll::Ready(Some(b));
        }
        core::task::Poll::Pending
    }
}

/// Construct a new stream for general use entirely outside of irq handlers
pub fn new_stream<T>(queue_size: usize, num_wakers: usize) -> (StreamReader<T>, StreamWriter<T>) {
    let queue = Arc::new(crossbeam::queue::ArrayQueue::new(queue_size));
    let wakers = Arc::new(crossbeam::queue::ArrayQueue::new(num_wakers));
    let write_wakers = Arc::new(crossbeam::queue::ArrayQueue::new(num_wakers));
    (
        StreamReader {
            queue: queue.clone(),
            wakers: wakers.clone(),
            write_wakers: write_wakers.clone(),
            _marker: NotSafeForInterrupts,
        },
        StreamWriter {
            queue: queue.clone(),
            wakers: wakers.clone(),
            write_wakers,
            _marker: NotSafeForInterrupts,
        },
    )
}

/// Test that both kinds of stream hand an element to the reader, and that a writer waiting for
/// room is resumed by the read that creates it.
///
/// Udp delivery goes through every path checked here, and each of them has been broken once:
///
/// * The write half of the non interrupt stream was declared as an `async fn` returning the
///   future that performs the write, which makes `write(x).await` build that future, take no step
///   into it, and drop it. Nothing was ever queued, so no bound port ever saw a datagram.
/// * A write that succeeded did not wake the reader waiting on an empty queue, so a datagram sat
///   in the queue until something else wrote.
/// * A write that found the queue full parked on the queue of reader wakers, which only writers
///   ever drain, so the writer was never resumed. The one task that receives every frame was
///   stranded by a single listener that stopped reading.
#[doors_macros::doors_test]
fn stream_delivery_test() -> Result<(), ()> {
    use core::future::Future;
    use core::pin::Pin;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::{Context, Poll, Waker};
    use futures::StreamExt;

    /// A waker that counts the wakeups given to it, so that a wakeup can be looked for instead of
    /// waiting for the task it would have resumed.
    #[derive(Default)]
    struct CountingWaker {
        /// The number of times this waker was woken
        wakes: AtomicUsize,
    }

    impl alloc::task::Wake for CountingWaker {
        fn wake(self: alloc::sync::Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &alloc::sync::Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The number of wakeups a waker has been given.
    fn wakes(counter: &CountingWaker) -> usize {
        counter.wakes.load(Ordering::SeqCst)
    }

    let (mut reader, writer) = new_stream::<u32>(2, 4);
    // Room for exactly two elements, so a third write has to wait rather than be accepted.
    writer.try_write(1).map_err(|_| ())?;
    writer.try_write(2).map_err(|_| ())?;
    if writer.try_write(3).is_ok() {
        return Err(());
    }
    // A write with no room suspends, and nothing less than a read can resume it.
    let woken = alloc::sync::Arc::new(CountingWaker::default());
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    let mut pending = writer.write(3);
    if !matches!(Pin::new(&mut pending).poll(&mut cx), Poll::Pending) {
        return Err(());
    }
    if wakes(&woken) != 0 {
        return Err(());
    }
    if reader.get_next() != Some(1) {
        return Err(());
    }
    if wakes(&woken) != 1 {
        return Err(());
    }
    if !matches!(Pin::new(&mut pending).poll(&mut cx), Poll::Ready(())) {
        return Err(());
    }
    // The element the write waited to hand over is queued behind the one that already fit.
    if reader.get_next() != Some(2) || reader.get_next() != Some(3) {
        return Err(());
    }
    // A write that fits wakes a reader waiting for data.
    let sleeping = alloc::sync::Arc::new(CountingWaker::default());
    let sleep_waker = Waker::from(sleeping.clone());
    let mut cx = Context::from_waker(&sleep_waker);
    let mut next = reader.next();
    if !matches!(Pin::new(&mut next).poll(&mut cx), Poll::Pending) {
        return Err(());
    }
    writer.try_write(4).map_err(|_| ())?;
    if wakes(&sleeping) == 0 {
        return Err(());
    }
    if !matches!(Pin::new(&mut next).poll(&mut cx), Poll::Ready(Some(4))) {
        return Err(());
    }
    // The read borrow of `reader` has to end before the stream below is used again.
    drop(next);

    // The guarded stream carries frames to and from every network adapter, and is the one the
    // code answering arp requests hands frames to.
    let guard = IrqGuardedInner::new(IrqNumbers::None, false, false, |_| {}, |_| {});
    let (irq_reader, irq_writer) = new_irq_stream::<u32>(&guard, 2, 4);
    // What the interrupt handler does on receive has to reach a reader immediately.
    irq_writer.push_interrupt(1).map_err(|_| ())?;
    if irq_reader.get_next() != Some(1) {
        return Err(());
    }
    irq_writer.try_write(2).map_err(|_| ())?;
    irq_writer.try_write(3).map_err(|_| ())?;
    if irq_writer.try_write(4).is_ok() {
        return Err(());
    }
    let woken = alloc::sync::Arc::new(CountingWaker::default());
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    let mut pending = irq_writer.write(4);
    if !matches!(Pin::new(&mut pending).poll(&mut cx), Poll::Pending) {
        return Err(());
    }
    if irq_reader.get_next() != Some(2) {
        return Err(());
    }
    if wakes(&woken) != 1 {
        return Err(());
    }
    if !matches!(Pin::new(&mut pending).poll(&mut cx), Poll::Ready(())) {
        return Err(());
    }
    if irq_reader.get_next() != Some(3) || irq_reader.get_next() != Some(4) {
        return Err(());
    }
    Ok(())
}
