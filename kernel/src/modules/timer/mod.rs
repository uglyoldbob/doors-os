//! Timer related code

use alloc::boxed::Box;

use crate::Arc;
#[cfg(kernel_machine = "stm32f769i-disco")]
use crate::LockedArc;

#[cfg(kernel_machine = "stm32f769i-disco")]
pub mod stm32f769;

#[doors_macros::module_builtin_attr(hpet, "true")]
pub mod hpet;

#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
pub mod x86;

/// The address of a free running counter, registered by a timer hardware that has one.
///
/// Zero means no counter has been registered.
static COUNTER_ADDRESS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// The period of that counter in femtoseconds, or zero when there is no counter.
///
/// Held at 32 bits because that is the width of the register it comes from, and because a machine
/// narrower than a word cannot perform an 8 byte atomic at all: on i486, which has no `cmpxchg8b`,
/// an `AtomicU64` turns into a call to `__atomic_load_8` that nothing in the kernel implements.
static COUNTER_PERIOD_FS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Offer a free running counter as the machine's monotonic clock.
///
/// This exists because a count of scheduler yields is not a measurement of time. A pass over a
/// run queue whose tasks are all parked takes nanoseconds, so anything calibrated in yields is a
/// fraction of its nominal length whenever the machine happens to be quiet - which is precisely
/// when a driver waiting for a peer most needs the wait to be real.
///
/// The counter is read directly rather than through the owning device's guards: it is read only,
/// and a driver taking a device guard just to ask what time it is would mask that device's
/// interrupt line to do it.
pub fn set_counter(address: usize, period_fs: u32) {
    if address != 0 && period_fs != 0 {
        COUNTER_PERIOD_FS.store(period_fs, core::sync::atomic::Ordering::Relaxed);
        COUNTER_ADDRESS.store(address, core::sync::atomic::Ordering::Release);
    }
}

/// Microseconds since the counter began, or [None] when the machine offers no counter.
///
/// The value is only meaningful against other values read from the same counter, so every caller
/// takes the difference; it is also what an hpet reports, which starts at zero when the chip is
/// reset and is not reset by this kernel.
pub fn micros() -> Option<u64> {
    let address = COUNTER_ADDRESS.load(core::sync::atomic::Ordering::Acquire);
    let period = COUNTER_PERIOD_FS.load(core::sync::atomic::Ordering::Relaxed);
    if address == 0 || period == 0 {
        return None;
    }
    // SAFETY: the address is that of a memory mapped counter, registered by the device that maps
    // it, and the read below is 8 bytes wide, which is the width of every hpet main counter.
    #[cfg(target_pointer_width = "64")]
    let ticks = unsafe { core::ptr::read_volatile(address as *const u64) };
    #[cfg(target_pointer_width = "32")]
    let ticks = {
        // Here an 8 byte read is two 4 byte loads with nothing between them, so the halves are
        // taken around a second reading of the high one: when both agree the pair belongs together.
        // Only the low half can roll over underneath a reader, which is why one retry settles it, and
        // the counter only ever rises, so the loop cannot spin on a counter that has stopped.
        let low = address as *const u32;
        // SAFETY: the counter is 8 bytes wide and 8 byte aligned, so the word after it is its high
        // half, and every read is of memory the registering device mapped.
        unsafe {
            let high = low.add(1);
            loop {
                let before = core::ptr::read_volatile(high);
                let low = core::ptr::read_volatile(low);
                if core::ptr::read_volatile(high) == before {
                    break ((before as u64) << 32) | low as u64;
                }
            }
        }
    };
    // Multiplied in the wider type so that the product cannot overflow before the division,
    // which on a 100 MHz counter would happen a little over five hours after boot.
    Some(((ticks as u128 * period as u128) / 1_000_000_000) as u64)
}

/// The errors that can occur obtaining a timer
#[derive(Debug)]
pub enum TimerError {
    /// The timer desired is in use
    TimerIsAlreadyUsed,
    /// Invalid timer number specified
    InvalidTimerIndex,
}

/// An iterator over timer channels
pub enum TimerIterator {
    /// A dummy iterator
    Dummy(DummyTimerIterator),
    /// The stm32f769 iterator
    #[cfg(kernel_machine = "stm32f769i-disco")]
    Stm32f769(stm32f769::TimerIterator),
    /// hpet iterator
    #[cfg(any(kernel_machine = "pc32", kernel_machine = "pc64"))]
    Hpet(hpet::HpetTimerIterator),
    /// The pit iterator
    #[cfg(any(kernel_machine = "pc32", kernel_machine = "pc64"))]
    Pit(DummyTimerIterator),
}

impl Iterator for TimerIterator {
    type Item = u8;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Dummy(t) => t.next(),
            #[cfg(kernel_machine = "stm32f769i-disco")]
            Self::Stm32f769(t) => t.next(),
            #[cfg(any(kernel_machine = "pc32", kernel_machine = "pc64"))]
            Self::Hpet(t) => t.next(),
            #[cfg(any(kernel_machine = "pc32", kernel_machine = "pc64"))]
            Self::Pit(t) => t.next(),
        }
    }
}

/// The trait implemented by timer provider implementations. A timer provider provides one or more timer instances,
#[enum_dispatch::enum_dispatch]
pub trait TimerTrait {
    /// Iterate over all timer channels
    fn iter(&self) -> TimerIterator;
    /// Get a timer channel
    fn get_timer(
        &mut self,
        i: u8,
        ms: u16,
        cb: TimerCallbackWithUsage,
    ) -> Result<TimerInstance, TimerError>;
}

/// Implemented by timers that can delay for arbitrary periods of time
#[async_trait::async_trait]
pub trait ArbitraryTimerTrait {
    /// Delay a specified number of milliseconds. This will be eventually deprecated and removed.
    fn delay_ms_sync(&self, ms: u32);
    /// Delay a specified number of microseconds. This will be eventually deprecated and removed.
    fn delay_us_sync(&self, us: u32);
    /// Asynchronously delay the specified number of milliseconds
    async fn delay_ms_async(&self, ms: u32);
}

/// Find and reserve the first available timer that supports arbitrary timing for the given number of milliseconds.
async fn get_async_timer(ms: u32) -> Option<TimerInstance> {
    let mut timers = crate::kernel::TIMERS.lock().await;
    for t in timers.iter_mut() {
        let mut t = t.lock().await;
        for tm in t.iter() {
            crate::VGA.print_str(&alloc::format!("ASYNC CHECKING TIMER {}\r\n", tm));
            let tmm = t.get_timer(
                tm,
                ms as u16,
                TimerCallbackWithUsage::Single(Some(Arc::new(Box::new(|_| {})))),
            );
            if let Ok(tmm) = tmm {
                if let Some(_at) = tmm.supports_arbitrary_timing() {
                    crate::VGA.print_str(&alloc::format!("ASYNC TIMER USAGE IS {}\r\n", tm));
                    return Some(tmm);
                } else {
                    crate::VGA.print_str(&alloc::format!(
                        "TIMER {} CANNOT DO ARBITRARY TIMING?\r\n",
                        tm
                    ));
                }
            } else {
                crate::VGA.print_str(&alloc::format!("TIMER {} IS BUSY?\r\n", tm));
            }
        }
    }
    None
}

/// Delay the specified number of milliseconds asynchronously.
pub async fn delay_ms_async(ms: u32) {
    if let Some(tm) = get_async_timer(ms).await {
        if let Some(at) = tm.supports_arbitrary_timing() {
            at.delay_ms_async(ms).await;
            return;
        } else {
            crate::VGA.print_str("TIMER NO NO LONGER SUPPORTS ARBITRARY TIMING??\r\n");
        }
    }
    panic!()
}

/// Delay a specified number of milliseconds. This will eventually be deprecated and removed
pub fn delay_ms_sync(ms: u32) {
    let mut timers = crate::kernel::TIMERS.sync_lock();
    for t in timers.iter_mut() {
        let mut t = t.sync_lock();
        for tm in t.iter() {
            let tmm = t.get_timer(
                tm,
                ms as u16,
                TimerCallbackWithUsage::Single(Some(Arc::new(Box::new(|_| {})))),
            );
            if let Ok(tmm) = tmm {
                if let Some(tmm) = tmm.supports_arbitrary_timing() {
                    tmm.delay_ms_sync(ms);
                    return;
                }
            } else {
                crate::VGA.print_str(&alloc::format!("TIMER {} not available\r\n", tm));
            }
        }
    }
    panic!()
}

/// The inner trait implemented by a single timer instance
#[enum_dispatch::enum_dispatch]
pub trait TimerInstanceTrait {
    /// Does the timer support arbitrary timing
    fn supports_arbitrary_timing(&self) -> Option<&dyn ArbitraryTimerTrait>;
    /// Start or restart a oneshot timer
    fn start_oneshot(&self);
    /// Manually trigger the interrupt for the timer
    fn manually_trigger(&self);
}

/// An enumeration the types of timer instances
#[doors_macros::enum_module_filter]
#[derive(Clone)]
#[enum_dispatch::enum_dispatch(TimerInstanceTrait)]
pub enum TimerInstance {
    /// The stm32f769 basic timer instance
    #[cfg(kernel_machine = "stm32f769i-disco")]
    BasicStm327f69Timer(Arc<stm32f769::Timer>),
    /// The pit timer instance for x86
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    X86PitTimer(Arc<x86::PitChannel>),
    /// A single channel for the hpet timer
    #[doors_module = "hpet"]
    HpetChannel(Arc<hpet::HpetChannel>),
    /// A dummy timer inner instance
    DummyInner(Arc<DummyTimerInner>),
}

/// A weak timer reference
#[doors_macros::enum_module_filter]
#[derive(Clone)]
pub enum WeakTimerInstance {
    /// The stm32f769 basic timer instance
    #[cfg(kernel_machine = "stm32f769i-disco")]
    BasicStm327f69Timer(crate::Weak<stm32f769::Timer>),
    /// The pit timer instance for x86
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    X86PitTimer(crate::Weak<x86::PitChannel>),
    /// A single channel for the hpet timer
    #[doors_module = "hpet"]
    HpetChannel(crate::Weak<hpet::HpetChannel>),
    /// A dummy timer inner instance
    DummyInner(crate::Weak<DummyTimerInner>),
}

impl WeakTimerInstance {
    /// Upgrade the reference to a strong one if possible
    pub fn upgrade(&self) -> Option<TimerInstance> {
        match self {
            #[cfg(kernel_machine = "stm32f769i-disco")]
            Self::BasicStm327f69Timer(a) => a.upgrade().map(|a| a.into()),
            #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
            Self::X86PitTimer(a) => a.upgrade().map(|a| a.into()),
            #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
            Self::HpetChannel(a) => a.upgrade().map(|a| a.into()),
            Self::DummyInner(a) => a.upgrade().map(|a| a.into()),
        }
    }
}

impl TimerInstance {
    /// Produce a weak instance
    pub fn downgrade(&self) -> WeakTimerInstance {
        match self {
            #[cfg(kernel_machine = "stm32f769i-disco")]
            Self::BasicStm327f69Timer(a) => {
                WeakTimerInstance::BasicStm327f69Timer(Arc::downgrade(a))
            }
            #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
            Self::X86PitTimer(a) => WeakTimerInstance::X86PitTimer(Arc::downgrade(a)),
            #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
            Self::HpetChannel(a) => WeakTimerInstance::HpetChannel(Arc::downgrade(a)),
            Self::DummyInner(a) => WeakTimerInstance::DummyInner(Arc::downgrade(a)),
        }
    }
}

/// An enumeration of all the types of timers
#[doors_macros::enum_module_filter]
#[enum_dispatch::enum_dispatch(TimerTrait)]
pub enum Timer {
    /// The stm32f769 timer module
    #[cfg(kernel_machine = "stm32f769i-disco")]
    Stm32f769(LockedArc<stm32f769::TimerGroup>),
    /// The pit timer for x86
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    X86Pit(x86::Pit),
    /// The hpet timer (usually for x86 platforms)
    #[doors_module = "hpet"]
    Hpet(hpet::Hpet),
    /// The dummy implementation
    Dummy(DummyTimer),
}

/// The secondary type for a timer callback function
type TimerCallback2 = dyn Fn() + crate::Interrupt + Send + Sync + 'static;
/// The type for a callback function in the timer code
type TimerCallback = dyn Fn(WeakTimerInstance) + crate::Interrupt + Send + Sync + 'static;

/// A timer callback that defines how many times it should be called
pub enum TimerCallback2WithUsage {
    /// The callback is used one time then deleted
    Single(Option<Arc<Box<TimerCallback2>>>),
    /// The callback is used multiple times
    Multiple(Arc<Box<TimerCallback2>>),
    /// None
    None,
}

/// A timer callback that defines how many times it should be called
pub enum TimerCallbackWithUsage {
    /// The callback is used one time then deleted
    Single(Option<Arc<Box<TimerCallback>>>),
    /// The callback is used multiple times
    Multiple(Arc<Box<TimerCallback>>),
    /// None
    None,
}

impl TimerCallback2WithUsage {
    /// Take the callback
    pub fn take(&mut self) -> Option<Arc<Box<TimerCallback2>>> {
        match self {
            Self::Single(a) => a.take(),
            Self::Multiple(a) => Some(a.clone()),
            Self::None => None,
        }
    }
}

/// An iterator over nothing
pub struct DummyTimerIterator {}

impl Iterator for DummyTimerIterator {
    type Item = u8;
    fn next(&mut self) -> Option<Self::Item> {
        None
    }
}

/// A dummy implementation of a timer
pub struct DummyTimer {}

/// An inner implementation for a dummy timer
pub struct DummyTimerInner {}

impl Drop for DummyTimerInner {
    fn drop(&mut self) {}
}

impl TimerInstanceTrait for Arc<DummyTimerInner> {
    fn supports_arbitrary_timing(&self) -> Option<&dyn ArbitraryTimerTrait> {
        None
    }

    fn start_oneshot(&self) {
        panic!();
    }

    fn manually_trigger(&self) {
        panic!();
    }
}

impl TimerTrait for DummyTimer {
    fn get_timer(
        &mut self,
        _i: u8,
        _ms: u16,
        _cb: TimerCallbackWithUsage,
    ) -> Result<TimerInstance, TimerError> {
        Err(TimerError::TimerIsAlreadyUsed)
    }

    fn iter(&self) -> TimerIterator {
        TimerIterator::Dummy(DummyTimerIterator {})
    }
}
