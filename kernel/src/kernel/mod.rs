//! This is where the kernel structures are defined and where the code for interacting with them lives.

#[cfg(target_arch = "arm")]
pub mod arm;

#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
pub mod x86;

use crate::{AsyncLocked, AsyncLockedArc, Locked, LockedArc};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use lazy_static::lazy_static;

pub mod stack;

/// A container of type T for a device that must be returned to its original container
pub struct OwnedDevice<T> {
    /// The module that is contained
    module: Option<T>,
    /// The returning code
    ret: Box<dyn Fn(T) + Send>,
}

impl<T> OwnedDevice<T> {
    /// Convert a device from one type of device to another, specifying another level of return functionality
    pub fn convert<U: 'static>(
        mut self,
        conversion: impl FnOnce(T) -> U,
        retf: impl Fn(U) + Send + 'static,
    ) -> OwnedDevice<U> {
        let m = self.module.take();
        OwnedDevice {
            module: m.map(conversion),
            ret: Box::new(retf),
        }
    }

    /// Build a self that does not get returned to anywhere, making it a free-range item
    pub fn free_range(t: T) -> Self {
        Self {
            module: Some(t),
            ret: Box::new(|_| ()),
        }
    }
}

impl<T> core::ops::Deref for OwnedDevice<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.module.as_ref().unwrap()
    }
}

impl<T> core::ops::DerefMut for OwnedDevice<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.module.as_mut().unwrap()
    }
}

impl<T> Drop for OwnedDevice<T> {
    fn drop(&mut self) {
        let m = self.module.take();
        if let Some(m) = m {
            (self.ret)(m);
        }
    }
}

/// This is the main struct for interacting with the gpio system
pub struct GpioHandler {
    /// The individual gpio modules
    gpios: Vec<Arc<Locked<crate::modules::gpio::Gpio>>>,
}

impl GpioHandler {
    /// Create a new empty set of gpio modules
    fn new() -> Self {
        Self { gpios: Vec::new() }
    }

    /// Add a gpio module to the system
    pub fn register_gpios(&mut self, g: crate::modules::gpio::Gpio) {
        self.gpios.push(Arc::new(Locked::new(g)));
    }

    /// Get a gpio module
    pub fn module(&mut self, i: usize) -> Arc<Locked<crate::modules::gpio::Gpio>> {
        self.gpios[i].clone()
    }
}

/// The handout for code wanting to take a serial module from the collection
pub struct OwnedSerialModule {
    /// The module that is contained
    module: Option<crate::modules::serial::Serial>,
    /// The index for the serial module in the handler
    index: usize,
    /// The handler to return the module to when finished
    handler: &'static Locked<SerialHandler>,
}

impl core::ops::Deref for OwnedSerialModule {
    type Target = crate::modules::serial::Serial;
    fn deref(&self) -> &Self::Target {
        self.module.as_ref().unwrap()
    }
}

impl core::ops::DerefMut for OwnedSerialModule {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.module.as_mut().unwrap()
    }
}

impl Drop for OwnedSerialModule {
    fn drop(&mut self) {
        self.handler
            .return_module(self.index, self.module.take().unwrap());
    }
}

/// Tracks all of the serial ports in the system
pub struct SerialHandler {
    /// The individual devices
    devs: Vec<Option<crate::modules::serial::Serial>>,
}

impl SerialHandler {
    /// Create a new empty set of serial modules
    fn new() -> Self {
        Self { devs: Vec::new() }
    }

    /// Add a serial module to the system
    pub fn register_serial(&mut self, m: crate::modules::serial::Serial) {
        self.devs.push(Some(m));
    }

    /// Does the module index exist?
    pub fn exists(&self, i: usize) -> bool {
        i < self.devs.len() && self.devs[i].is_some()
    }

    /// Borrow a serial module
    pub fn borrow_module(&mut self, i: usize) -> &mut Option<crate::modules::serial::Serial> {
        &mut self.devs[i]
    }

    /// Iterate over all serial ports
    pub fn iter(&mut self) -> core::slice::Iter<'_, Option<crate::modules::serial::Serial>> {
        self.devs.iter()
    }
}

impl Locked<SerialHandler> {
    /// Get a serial device
    pub fn take_device(
        &'static self,
        i: usize,
    ) -> Option<OwnedDevice<crate::modules::serial::Serial>> {
        let mut s = self.sync_lock();
        let m = if i < s.devs.len() {
            s.devs[i].take()
        } else {
            None
        };
        drop(s);
        m.map(|a| OwnedDevice {
            module: Some(a),
            ret: Box::new(move |t| {
                self.return_module(i, t);
            }),
        })
    }

    /// Return a serial module
    fn return_module(&self, i: usize, m: crate::modules::serial::Serial) {
        let mut s = self.sync_lock();
        if s.devs[i].is_none() {
            s.devs[i].replace(m);
        }
    }
}

/// Tracks all timers in the kernel
pub struct TimerHandler {
    /// The timer providers
    timerp: Vec<AsyncLockedArc<crate::modules::timer::Timer>>,
}

impl TimerHandler {
    /// Create a new empty set of serial modules
    fn new() -> Self {
        Self { timerp: Vec::new() }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    /// Replace the first pit found with the specified hpet timer
    pub fn replace_pit(&mut self, hpet: crate::modules::timer::hpet::Hpet) {
        let mut found_pit = None;
        for (i, t) in self.timerp.iter_mut().enumerate() {
            let mut t2 = t.sync_lock();
            {
                let t3: &mut crate::modules::timer::Timer = &mut t2;
                if let crate::modules::timer::Timer::X86Pit(_pit) = t3 {
                    found_pit = Some(i);
                }
            }
        }
        if let Some(i) = found_pit {
            let a = self.timerp.get_mut(i).unwrap();
            let mut pit = AsyncLockedArc::new(hpet.into());
            core::mem::swap(a, &mut pit);
            crate::VGA.print_str("Replaced the PIT with HPET\r\n");
            drop(pit);
        }
    }

    /// Get an interator over all of the timers
    pub fn iter_mut(
        &mut self,
    ) -> core::slice::IterMut<AsyncLockedArc<crate::modules::timer::Timer>> {
        self.timerp.iter_mut()
    }

    /// Add a serial module to the system
    pub fn register_timer(&mut self, m: crate::modules::timer::Timer) {
        self.timerp.push(AsyncLockedArc::new(m));
    }

    /// Get a serial module
    pub fn module(&mut self, i: usize) -> AsyncLockedArc<crate::modules::timer::Timer> {
        self.timerp[i].clone()
    }
}

/// Tracks all displays in the kernel
pub struct DisplayHandler {
    /// The dsi displays
    displays: Vec<LockedArc<crate::modules::video::Display>>,
}

impl Default for DisplayHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayHandler {
    /// Create a new handler
    pub fn new() -> Self {
        Self {
            displays: Vec::new(),
        }
    }

    /// Register a display
    pub fn register_display(&mut self, d: crate::modules::video::Display) {
        self.displays.push(LockedArc::new(d));
    }

    /// Does the module index exist?
    pub fn exists(&self, i: usize) -> bool {
        i < self.displays.len()
    }

    /// Get a display module
    pub fn module(&mut self, i: usize) -> LockedArc<crate::modules::video::Display> {
        self.displays[i].clone()
    }
}

/// Tracks all rng devices in the kernel
pub struct RngHandler {
    /// The timer providers
    rng: Vec<AsyncLockedArc<crate::modules::rng::Rng>>,
}

impl RngHandler {
    /// Create a new empty set of serial modules
    fn new() -> Self {
        Self { rng: Vec::new() }
    }

    /// Add a serial module to the system
    pub fn register_rng(&mut self, m: crate::modules::rng::Rng) {
        self.rng.push(AsyncLockedArc::new(m));
    }

    /// Does the module index exist?
    pub fn exists(&self, i: usize) -> bool {
        i < self.rng.len()
    }

    /// Get a rng module
    pub fn module(&mut self, i: usize) -> AsyncLockedArc<crate::modules::rng::Rng> {
        self.rng[i].clone()
    }
}

lazy_static! {
    /// The entire list of gpios for the kernel
    pub static ref GPIO: Locked<GpioHandler> =
        Locked::new(GpioHandler::new());
    /// The list of all serial ports for the kernel
    pub static ref SERIAL: Locked<SerialHandler> =
        Locked::new(SerialHandler::new());
    /// The list of all timers for the kernel
    pub static ref TIMERS: AsyncLocked<TimerHandler> =
        AsyncLocked::new(TimerHandler::new());
    /// The list of the displays for the kernel
    pub static ref DISPLAYS : Locked<DisplayHandler> =
        Locked::new(DisplayHandler::new());
    /// The list of rng devices for the kernel
    pub static ref RNGS : AsyncLocked<RngHandler> =
        AsyncLocked::new(RngHandler::new());
}

/// This trait defines system specific elements
#[enum_dispatch::enum_dispatch]
pub trait SystemTrait {
    /// Enable interrupts
    fn enable_interrupts(&self);
    /// Disable interrupts
    fn disable_interrupts(&self);
    /// Report whether maskable interrupts are currently enabled.
    ///
    /// Critical sections have to ask this rather than assume they were the ones that masked: a
    /// section that simply enabled on exit would open interrupts in the middle of an outer section
    /// that had deliberately closed them.
    fn interrupts_enabled(&self) -> bool;
    /// Disable interrupts for the given closure
    ///
    /// The previous state is restored, not cleared: this is called from inside already masked code
    /// (device guards mask a line through here), and unconditionally enabling handed a pending
    /// interrupt a window inside sections that exist to keep interrupts off.
    fn disable_interrupts_for<T>(&self, mut f: impl FnMut() -> T) -> T {
        let restore = self.interrupts_enabled();
        self.disable_interrupts();
        let r = f();
        if restore {
            self.enable_interrupts();
        }
        r
    }
    /// Register an irq handler
    fn register_irq_handler<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        irq: u8,
        handler: F,
    ) -> bool;
    /// Unregister an irq handler
    ///
    /// # Safety
    ///
    /// Mask the line first with [`SystemTrait::disable_irq`]. A handler that is already running
    /// keeps a reference to itself, so this cannot pull the closure out from under a call in
    /// progress, but an event delivered afterwards has nothing to service it: a level sensitive
    /// device holds its line asserted and is never acknowledged, so it re-asserts as fast as the
    /// controller will deliver it.
    unsafe fn unregister_irq_handler(&self, irq: u8);
    /// Unregister an exception handler
    ///
    /// # Safety
    ///
    /// Same reasoning as [`SystemTrait::unregister_irq_handler`]: a handler already running keeps
    /// itself alive, but an exception raised afterwards has no handler.
    unsafe fn unregister_exception_handler(&self, exception: u8);
    /// Register an exception handler
    fn register_exception_handler<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        exception: u8,
        handler: F,
    ) -> bool;
    /// Get a software interrupt
    fn get_software_interrupt<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        h: F,
    ) -> Option<SoftwareInterrupt>;
    /// Enable IRQ
    fn enable_irq(&self, irq: u8);
    /// Disable IRQ
    fn disable_irq(&self, irq: u8);
    /// System required init code
    fn init(&self);
    /// Print debug stuff for acpi
    async fn acpi_debug(&self);
    /// Get the details for the boot/main stack of the kernel. Return is in the form of start address and size in bytes
    fn main_stack(&self) -> (usize, usize);
    /// The the single byte opcode (if it exists) for a breakpoint instruction
    fn breakpoint(&self) -> Option<u8>;
    /// Create a new process
    fn create_process(&self, b: &object::File) -> Result<(), ()>;
}

/// This struct implements the SystemTrait
#[derive(Clone)]
#[enum_dispatch::enum_dispatch(SystemTrait)]
pub enum System {
    #[cfg(target_arch = "arm")]
    /// The cortex-m based stm32 system code
    Stm32f769(crate::kernel::arm::Stm32System),
    #[cfg(target_arch = "x86")]
    /// The x86 64 system code
    X86_32(LockedArc<crate::boot::x86::boot32::X86System<'static>>),
    #[cfg(target_arch = "x86_64")]
    /// The x86 64 system code
    X86_64(LockedArc<crate::boot::x86::boot64::X86System<'static>>),
    /// A dummy do nothing system
    NullSys(NullSystem),
}

impl Default for System {
    fn default() -> Self {
        System::NullSys(NullSystem {})
    }
}

/// A system that only will be used on startup
#[derive(Clone)]
pub struct NullSystem {}

impl NullSystem {
    /// Create a new system. This is a const fn so it can be done at compile time. Into functions are not constant yet.
    pub const fn new_sys() -> System {
        System::NullSys(Self {})
    }
}

impl SystemTrait for NullSystem {
    fn enable_interrupts(&self) {}
    fn disable_interrupts(&self) {}
    fn interrupts_enabled(&self) -> bool {
        // Nothing this system does has an effect on the cpu, so reporting interrupts as off keeps
        // callers from thinking they masked something.
        false
    }
    fn register_irq_handler<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        _irq: u8,
        _handler: F,
    ) -> bool {
        false
    }
    fn enable_irq(&self, _irq: u8) {}
    fn disable_irq(&self, _irq: u8) {}
    fn init(&self) {}
    #[cfg_attr(feature = "backtrace", doors_macros::framed)]
    async fn acpi_debug(&self) {}
    fn main_stack(&self) -> (usize, usize) {
        (0, 0)
    }

    fn breakpoint(&self) -> Option<u8> {
        None
    }

    fn get_software_interrupt<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        _h: F,
    ) -> Option<SoftwareInterrupt> {
        None
    }

    unsafe fn unregister_exception_handler(&self, _exception: u8) {}

    unsafe fn unregister_irq_handler(&self, _irq: u8) {}

    fn register_exception_handler<F: FnMut() + Send + Sync + crate::Interrupt + 'static>(
        &self,
        _exception: u8,
        _handler: F,
    ) -> bool {
        false
    }

    fn create_process(&self, _b: &object::File) -> Result<(), ()> {
        Err(())
    }
}

/// The trait for calling software interrupts created by a system
#[enum_dispatch::enum_dispatch]
pub trait SoftwareInterruptTrait {
    /// Call the software interrupt
    fn call(&self);
}

/// An interrupt controller for the system
#[enum_dispatch::enum_dispatch(SoftwareInterruptTrait)]
pub enum SoftwareInterrupt {
    #[cfg(target_arch = "x86")]
    /// The x86 64 system code
    X86_32(x86::SoftIrq),
    #[cfg(target_arch = "x86_64")]
    /// The x86 64 system code
    X86_64(x86::SoftIrq),
    /// A dummy do nothing system
    Null(NullSoftIrq),
}

/// A null software interrupt that does nothing
pub struct NullSoftIrq {}

impl SoftwareInterruptTrait for NullSoftIrq {
    fn call(&self) {}
}

use spin::RwLock;

/// The global executor for the kernel
pub static EXECUTOR: RwLock<Option<crate::GlobalExecutor>> = RwLock::new(None);

/// The interrupt controller
pub static INTERRUPT_CONTROLLER: RwLock<Option<crate::modules::interrupt::InterruptController>> =
    RwLock::new(None);
