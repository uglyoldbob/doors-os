//! Boot code for the stm32F769i-disco development board

use crate::modules::video::mipi_dsi::MipiDsiTrait;
use crate::modules::video::TextDisplay;
use crate::{kernel, LockedArc};

pub mod memory;

extern "C" {
    /// Defines the start of the kernel for initial kernel load. This is defined by the linker script.
    pub static START_OF_BSS: u8;
    /// Defines the end of the kernel for the initial kernel load. This is defined by the linker script.
    pub static END_OF_BSS: u8;
    /// Defines the location for RAM data initial data
    pub static RAMLOAD: u8;
}

/// The definition of the isr table, starting at the nmi handler.
#[allow(dead_code)]
struct IsrTable {
    /// The non maskable interrupt handler.
    nmi: extern "C" fn(),
    /// The hard fault handler.
    hardfault: extern "C" fn(),
    /// The memory management fault handler.
    memory: extern "C" fn(),
    /// The bus fault handler.
    bus_fault: extern "C" fn(),
    /// The usage fault handler.
    use_fault: extern "C" fn(),
    /// Reserved vector.
    reserved1_1: u32,
    /// Reserved vector.
    reserved1_2: u32,
    /// Reserved vector.
    reserved1_3: u32,
    /// Reserved vector.
    reserved1_4: u32,
    /// The supervisor call handler.
    service: extern "C" fn(),
    /// The debug monitor handler.
    debug: extern "C" fn(),
    /// Reserved vector.
    reserved2: u32,
    /// The pending supervisor call handler.
    pending: extern "C" fn(),
    /// The system tick timer handler.
    systick: extern "C" fn(),
    /// The window watchdog interrupt handler.
    watchdog: extern "C" fn(),
    /// The programmable voltage detector interrupt handler.
    pvd: extern "C" fn(),
    /// The tamper and timestamp interrupt handler.
    tamp_stamp: extern "C" fn(),
    /// The RTC wakeup interrupt through the EXTI line handler.
    rtc_wakeup: extern "C" fn(),
    /// The flash memory interrupt handler.
    flash: extern "C" fn(),
    /// The reset and clock controller interrupt handler.
    rcc: extern "C" fn(),
    /// The external interrupt line 0 handler.
    exti0: extern "C" fn(),
    /// The external interrupt line 1 handler.
    exti1: extern "C" fn(),
    /// The external interrupt line 2 handler.
    exti2: extern "C" fn(),
    /// The external interrupt line 3 handler.
    exti3: extern "C" fn(),
    /// The external interrupt line 4 handler.
    exti4: extern "C" fn(),
    /// The DMA1 stream 0 interrupt handler.
    dma1_0: extern "C" fn(),
    /// The DMA1 stream 1 interrupt handler.
    dma1_1: extern "C" fn(),
    /// The DMA1 stream 2 interrupt handler.
    dma1_2: extern "C" fn(),
    /// The DMA1 stream 3 interrupt handler.
    dma1_3: extern "C" fn(),
    /// The DMA1 stream 4 interrupt handler.
    dma1_4: extern "C" fn(),
    /// The DMA1 stream 5 interrupt handler.
    dma1_5: extern "C" fn(),
    /// The DMA1 stream 6 interrupt handler.
    dma1_6: extern "C" fn(),
    /// The ADC1, ADC2 and ADC3 interrupt handler.
    adc: extern "C" fn(),
    /// The CAN1 transmit mailbox interrupt handler.
    can1_tx: extern "C" fn(),
    /// The CAN1 receive mailbox 0 interrupt handler.
    can1_rx0: extern "C" fn(),
    /// The CAN1 receive mailbox 1 interrupt handler.
    can1_rx1: extern "C" fn(),
    /// The CAN1 serial communication error interrupt handler.
    can1_sce: extern "C" fn(),
    /// The external interrupt line 5 to 9 handler.
    exti5_9: extern "C" fn(),
    /// The TIM1 break and TIM9 interrupt handler.
    tim1_9_brk: extern "C" fn(),
    /// The TIM1 update and TIM10 interrupt handler.
    tim1_10_update: extern "C" fn(),
    /// The TIM1 trigger and commutation and TIM11 interrupt handler.
    tim1_11_trigger_commutation: extern "C" fn(),
    /// The TIM1 capture compare interrupt handler.
    tim1_cc: extern "C" fn(),
    /// The TIM2 timer interrupt handler.
    tim2: extern "C" fn(),
    /// The TIM3 timer interrupt handler.
    tim3: extern "C" fn(),
    /// The TIM4 timer interrupt handler.
    tim4: extern "C" fn(),
    /// The I2C1 event interrupt handler.
    i2c1_event: extern "C" fn(),
    /// The I2C1 error interrupt handler.
    i2c1_err: extern "C" fn(),
    /// The I2C2 event interrupt handler.
    i2c2_event: extern "C" fn(),
    /// The I2C2 error interrupt handler.
    i2c2_err: extern "C" fn(),
    /// The SPI1 interrupt handler.
    spi1: extern "C" fn(),
    /// The SPI2 interrupt handler.
    spi2: extern "C" fn(),
    /// The USART1 interrupt handler.
    usart1: extern "C" fn(),
    /// The USART2 interrupt handler.
    usart2: extern "C" fn(),
    /// The USART3 interrupt handler.
    usart3: extern "C" fn(),
    /// The external interrupt line 10 to 15 handler.
    exti10_15: extern "C" fn(),
    /// The RTC alarm interrupt through the EXTI line handler.
    rtc_alarm: extern "C" fn(),
    /// The USB OTG full speed wakeup through the EXTI line interrupt handler.
    usb_otg_fs_wakeup: extern "C" fn(),
    /// The TIM8 break and TIM12 interrupt handler.
    tim8_12_break: extern "C" fn(),
    /// The TIM8 update and TIM13 interrupt handler.
    tim8_13_update: extern "C" fn(),
    /// The TIM8 trigger and commutation and TIM14 interrupt handler.
    tim8_14_trigger_commutation: extern "C" fn(),
    /// The TIM8 capture compare interrupt handler.
    tim8_cc: extern "C" fn(),
    /// The DMA1 stream 7 interrupt handler.
    dma1_7: extern "C" fn(),
    /// The flexible memory controller interrupt handler.
    fmc: extern "C" fn(),
    /// The SDMMC1 interrupt handler.
    sdmmc1: extern "C" fn(),
    /// The TIM5 timer interrupt handler.
    tim5: extern "C" fn(),
    /// The SPI3 interrupt handler.
    spi3: extern "C" fn(),
    /// The UART4 interrupt handler.
    uart4: extern "C" fn(),
    /// The UART5 interrupt handler.
    uart5: extern "C" fn(),
    /// The TIM6 timer and digital to analog converter interrupt handler.
    tim6_dac: extern "C" fn(),
    /// The TIM7 timer interrupt handler.
    tim7: extern "C" fn(),
    /// The DMA2 stream 0 interrupt handler.
    dma2_0: extern "C" fn(),
    /// The DMA2 stream 1 interrupt handler.
    dma2_1: extern "C" fn(),
    /// The DMA2 stream 2 interrupt handler.
    dma2_2: extern "C" fn(),
    /// The DMA2 stream 3 interrupt handler.
    dma2_3: extern "C" fn(),
    /// The DMA2 stream 4 interrupt handler.
    dma2_4: extern "C" fn(),
    /// The Ethernet interrupt handler.
    eth: extern "C" fn(),
    /// The Ethernet wakeup through the EXTI line interrupt handler.
    eth_wakeup: extern "C" fn(),
    /// The CAN2 transmit mailbox interrupt handler.
    can2_tx: extern "C" fn(),
    /// The CAN2 receive mailbox 0 interrupt handler.
    can2_rx0: extern "C" fn(),
    /// The CAN2 receive mailbox 1 interrupt handler.
    can2_rx1: extern "C" fn(),
    /// The CAN2 serial communication error interrupt handler.
    can2_sce: extern "C" fn(),
    /// The USB OTG full speed interrupt handler.
    usb_otg_fs: extern "C" fn(),
    /// The DMA2 stream 5 interrupt handler.
    dma2_5: extern "C" fn(),
    /// The DMA2 stream 6 interrupt handler.
    dma2_6: extern "C" fn(),
    /// The DMA2 stream 7 interrupt handler.
    dma2_7: extern "C" fn(),
    /// The USART6 interrupt handler.
    usart6: extern "C" fn(),
    /// The I2C3 event interrupt handler.
    i2c3_event: extern "C" fn(),
    /// The I2C3 error interrupt handler.
    i2c3_error: extern "C" fn(),
    /// The USB OTG endpoint 1 OUT interrupt handler.
    usb_otg_ep1_out: extern "C" fn(),
    /// The USB OTG endpoint 1 IN interrupt handler.
    usb_otg_ep1_in: extern "C" fn(),
    /// The USB OTG high speed wakeup through the EXTI line interrupt handler.
    usb_otg_hs_wakeup: extern "C" fn(),
    /// The USB OTG high speed interrupt handler.
    usb_otg_hs: extern "C" fn(),
    /// The digital camera interface interrupt handler.
    dcmi: extern "C" fn(),
    /// The cryptography processor interrupt handler.
    cryp: extern "C" fn(),
    /// The hash processor and random number generator interrupt handler.
    hash_rng: extern "C" fn(),
    /// The floating point unit interrupt handler.
    fpu: extern "C" fn(),
    /// The UART7 interrupt handler.
    uart7: extern "C" fn(),
    /// The UART8 interrupt handler.
    uart8: extern "C" fn(),
    /// The SPI4 interrupt handler.
    spi4: extern "C" fn(),
    /// The SPI5 interrupt handler.
    spi5: extern "C" fn(),
    /// The SPI6 interrupt handler.
    spi6: extern "C" fn(),
    /// The SAI1 serial audio interface interrupt handler.
    sai1: extern "C" fn(),
    /// The LCD TFT display controller interrupt handler.
    lcd_tft: extern "C" fn(),
    /// The LCD TFT display controller error interrupt handler.
    lcd_tft_error: extern "C" fn(),
    /// The DMA2D 2D graphics accelerator interrupt handler.
    dma2d: extern "C" fn(),
    /// The Quad-SPI interrupt handler.
    quadspi: extern "C" fn(),
    /// The low power timer 1 interrupt handler.
    lp_tim1: extern "C" fn(),
    /// The HDMI CEC interrupt handler.
    hdmi_cec: extern "C" fn(),
    /// The I2C4 event interrupt handler.
    i2c4_event: extern "C" fn(),
    /// The I2C4 error interrupt handler.
    i2c4_error: extern "C" fn(),
    /// The S/PDIF receiver interrupt handler.
    spdifrx: extern "C" fn(),
    /// The DSI host controller interrupt handler.
    dsi: extern "C" fn(),
    /// The DFSDM1 filter 0 interrupt handler.
    dfsdm1_0: extern "C" fn(),
    /// The DFSDM1 filter 1 interrupt handler.
    dfsdm1_1: extern "C" fn(),
    /// The DFSDM1 filter 2 interrupt handler.
    dfsdm1_2: extern "C" fn(),
    /// The DFSDM1 filter 3 interrupt handler.
    dfsdm1_3: extern "C" fn(),
    /// The SDMMC2 interrupt handler.
    sdmmc2: extern "C" fn(),
    /// The CAN3 transmit mailbox interrupt handler.
    can3_tx: extern "C" fn(),
    /// The CAN3 receive mailbox 0 interrupt handler.
    can3_rx0: extern "C" fn(),
    /// The CAN3 receive mailbox 1 interrupt handler.
    can3_rx1: extern "C" fn(),
    /// The CAN3 serial communication error interrupt handler.
    can3_sce: extern "C" fn(),
    /// The JPEG codec interrupt handler.
    jpeg: extern "C" fn(),
    /// The MDIO slave interrupt handler.
    mdios: extern "C" fn(),
}

impl IsrTable {
    /// Builds the interrupt vector table: the NMI entry points at the board's NMI handler,
    /// every other vector points at the shared interrupt dispatcher, and the reserved slots
    /// are zeroed.
    const fn build() -> Self {
        Self {
            nmi: nmi_handler,
            hardfault: default_handler,
            memory: default_handler,
            bus_fault: default_handler,
            use_fault: default_handler,
            reserved1_1: 0,
            reserved1_2: 0,
            reserved1_3: 0,
            reserved1_4: 0,
            service: default_handler,
            debug: default_handler,
            reserved2: 0,
            pending: default_handler,
            systick: default_handler,
            watchdog: default_handler,
            pvd: default_handler,
            tamp_stamp: default_handler,
            rtc_wakeup: default_handler,
            flash: default_handler,
            rcc: default_handler,
            exti0: default_handler,
            exti1: default_handler,
            exti2: default_handler,
            exti3: default_handler,
            exti4: default_handler,
            dma1_0: default_handler,
            dma1_1: default_handler,
            dma1_2: default_handler,
            dma1_3: default_handler,
            dma1_4: default_handler,
            dma1_5: default_handler,
            dma1_6: default_handler,
            adc: default_handler,
            can1_tx: default_handler,
            can1_rx0: default_handler,
            can1_rx1: default_handler,
            can1_sce: default_handler,
            exti5_9: default_handler,
            tim1_9_brk: default_handler,
            tim1_10_update: default_handler,
            tim1_11_trigger_commutation: default_handler,
            tim1_cc: default_handler,
            tim2: default_handler,
            tim3: default_handler,
            tim4: default_handler,
            i2c1_event: default_handler,
            i2c1_err: default_handler,
            i2c2_event: default_handler,
            i2c2_err: default_handler,
            spi1: default_handler,
            spi2: default_handler,
            usart1: default_handler,
            usart2: default_handler,
            usart3: default_handler,
            exti10_15: default_handler,
            rtc_alarm: default_handler,
            usb_otg_fs_wakeup: default_handler,
            tim8_12_break: default_handler,
            tim8_13_update: default_handler,
            tim8_14_trigger_commutation: default_handler,
            tim8_cc: default_handler,
            dma1_7: default_handler,
            fmc: default_handler,
            sdmmc1: default_handler,
            tim5: default_handler,
            spi3: default_handler,
            uart4: default_handler,
            uart5: default_handler,
            tim6_dac: default_handler,
            tim7: default_handler,
            dma2_0: default_handler,
            dma2_1: default_handler,
            dma2_2: default_handler,
            dma2_3: default_handler,
            dma2_4: default_handler,
            eth: default_handler,
            eth_wakeup: default_handler,
            can2_tx: default_handler,
            can2_rx0: default_handler,
            can2_rx1: default_handler,
            can2_sce: default_handler,
            usb_otg_fs: default_handler,
            dma2_5: default_handler,
            dma2_6: default_handler,
            dma2_7: default_handler,
            usart6: default_handler,
            i2c3_event: default_handler,
            i2c3_error: default_handler,
            usb_otg_ep1_out: default_handler,
            usb_otg_ep1_in: default_handler,
            usb_otg_hs_wakeup: default_handler,
            usb_otg_hs: default_handler,
            dcmi: default_handler,
            cryp: default_handler,
            hash_rng: default_handler,
            fpu: default_handler,
            uart7: default_handler,
            uart8: default_handler,
            spi4: default_handler,
            spi5: default_handler,
            spi6: default_handler,
            sai1: default_handler,
            lcd_tft: default_handler,
            lcd_tft_error: default_handler,
            dma2d: default_handler,
            quadspi: default_handler,
            lp_tim1: default_handler,
            hdmi_cec: default_handler,
            i2c4_event: default_handler,
            i2c4_error: default_handler,
            spdifrx: default_handler,
            dsi: default_handler,
            dfsdm1_0: default_handler,
            dfsdm1_1: default_handler,
            dfsdm1_2: default_handler,
            dfsdm1_3: default_handler,
            sdmmc2: default_handler,
            can3_tx: default_handler,
            can3_rx0: default_handler,
            can3_rx1: default_handler,
            can3_sce: default_handler,
            jpeg: default_handler,
            mdios: default_handler,
        }
    }
}

/// The isr table, starting at the NMI handler
#[used]
#[link_section = ".isr_vector"]
static ISR_TABLE: IsrTable = IsrTable::build();

use crate::modules::clock::{ClockProviderTrait, PllProviderTrait, PllTrait};
use crate::modules::gpio::GpioTrait;

/// The nmi handler
///
/// Stays terminal, but idles instead of spinning the cpu on an empty loop. Returning is not the
/// improvement it looks like: on this part the non-maskable source is typically the independent
/// watchdog, which cannot be cleared from the handler, so an immediate return re-enters the same
/// nmi at once and livelocks the core with no forward progress at all.
///
/// Nothing is printed here on purpose. A non-maskable event can arrive while the interrupted code
/// holds a lock, which is why the panic handler writes to the uart directly rather than going
/// through the console; reaching for the same locks here could wedge the machine before it even
/// parked. A debugger can still tell this was reached by halting in this function.
pub extern "C" fn nmi_handler() {
    loop {
        // SAFETY: `wfi` parks the core until an interrupt event; it touches no memory and no flags.
        unsafe { core::arch::asm!("wfi", options(nomem, preserves_flags)) };
    }
}

/// The default interrupt handler. All entries of the vector table point at the shared
/// interrupt dispatcher that looks up registered handlers based on the exception number.
pub use crate::modules::interrupt::arm::default_handler;

/// The entry point of the kernel
#[no_mangle]
pub extern "C" fn _start() -> ! {
    // Enable full access to the floating point unit registers, the interrupt entry stub
    // always saves and restores the callee saved floating point registers.
    unsafe {
        core::ptr::write_volatile(0xe000_ed88 as *mut u32, 0xf0_0000);
        core::arch::asm!("dsb", "isb");
    }

    let start_bss = unsafe { &START_OF_BSS } as *const u8 as usize;
    let end_bss = unsafe { &END_OF_BSS } as *const u8 as usize;
    let bss = unsafe { core::slice::from_raw_parts_mut(start_bss as *mut u8, end_bss - start_bss) };
    for e in bss {
        *e = 0;
    }

    let ramload = unsafe { &RAMLOAD } as *const u8 as usize;
    let ram =
        unsafe { core::slice::from_raw_parts_mut(0x2002_0000 as *mut u8, start_bss - 0x2002_0000) };
    let ram_data =
        unsafe { core::slice::from_raw_parts(ramload as *mut u8, start_bss - 0x2002_0000) };
    ram.clone_from_slice(ram_data);

    let mut h = super::HEAP_MANAGER.sync_lock();
    if end_bss < 0x2007_c000 {
        // The allocator keeps its node headers and its allocations aligned to the node size, so
        // the heap has to start on that alignment as well.
        let a = memory::HeapNode::NODEALIGN - 1;
        let end = if (end_bss & a) > 0 {
            let m = end_bss & !a;
            m + a + 1
        } else {
            end_bss
        };
        h.init(0, end, 0x2007_c000 - end);
    }
    drop(h);

    // Install the nvic as the interrupt controller and the real system implementation for
    // this board.
    crate::kernel::INTERRUPT_CONTROLLER.write().replace(
        crate::modules::interrupt::InterruptController::Nvic(
            crate::modules::interrupt::arm::Nvic::new(),
        ),
    );
    *crate::SYSTEM.write() = kernel::System::Stm32f769(kernel::arm::Stm32System::new());
    // Report hard faults on the console instead of silently spinning in the generic dispatcher.
    crate::modules::interrupt::arm::register_hardfault_diagnostics();

    let osc32 = crate::modules::clock::FixedClock::new(None);
    let oscmain = crate::modules::clock::FixedClock::new(Some(25_000_000));
    let oscint = crate::modules::clock::FixedClock::new(Some(16_000_000));
    let osc32int = crate::modules::clock::FixedClock::new(Some(32_000));

    let rcc_mod = unsafe { crate::modules::reset::stm32f769::Module::new(0x4002_3800) };
    let rcc_mod = LockedArc::new(rcc_mod);

    let ctree = crate::modules::clock::stm32f769::ClockTree::new(
        osc32.into(),
        oscmain.into(),
        oscint.into(),
        osc32int.into(),
        rcc_mod.clone(),
    );

    let ctree = LockedArc::new(ctree);

    let ctree_provider = crate::modules::clock::ClockProvider::Stm32f769Provider(ctree.clone());
    let ctree_pll = crate::modules::clock::PllProvider::Stm32f769(ctree.clone());

    // enable the power interface
    //crate::modules::clock::ClockProviderTrait::enable_clock(&ctree, 4 * 32 + 28);

    //let power = unsafe { crate::modules::power::stm32f769::Power::new(0x4000_7000) };
    //set vos for main power? (with power object)

    let mut r = rcc_mod.sync_lock();
    r.apb_dividers(4, 2);
    r.set_hse_bypass(true);
    drop(r);

    let mut fic =
        unsafe { crate::modules::memory::stm32f769::FlashInterfaceController::new(0x4002_3c00) };

    // enable the external oscillator
    crate::modules::clock::ClockProviderTrait::enable_clock(&ctree, 0);
    while !crate::modules::clock::ClockProviderTrait::clock_is_ready(&ctree, 0) {}

    //setup all three main pll of the system

    //setup the mco clock output
    let mut r = rcc_mod.sync_lock();
    r.set_mco1_pll();
    drop(r);

    let mut c = ctree.sync_lock();
    c.mux1_select(1); //select the external oscillator
    c.divider1_set(25); //divide down to a 1 mhz clock
    drop(c);
    let pllsetup = crate::modules::clock::PllProviderTrait::run_closure(&ctree_pll, 0, &|pll| {
        if pll.set_input_divider(1).is_ok()
            && pll.set_vco_frequency(432_000_000).is_ok()
            && pll.set_post_divider(0, 2).is_ok()
        {
            pll.enable_clock(0);
            while !pll.clock_is_ready(0) {}
            Ok(())
        } else {
            Err(())
        }
    })
    .unwrap();
    if pllsetup.is_err() {
        todo!("Figure out what to do here\r\n");
    }

    fic.set_wait_states(6);

    let mut c = ctree.sync_lock();
    c.main_mux_select(2); //use the pll as the sysclk
    drop(c);

    let ga = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 0, 0x4002_0000)
    });
    let gb = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 1, 0x4002_0400)
    });
    let gc = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 2, 0x4002_0800)
    });
    let gd = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 3, 0x4002_0c00)
    });
    let ge = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 4, 0x4002_1000)
    });
    let gf = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 5, 0x4002_1400)
    });
    let gg = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 6, 0x4002_1800)
    });
    let gh = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 7, 0x4002_1c00)
    });
    let gi = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 8, 0x4002_2000)
    });
    let gj = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 9, 0x4002_2400)
    });
    let gk = LockedArc::new(unsafe {
        crate::modules::gpio::stm32f769::Gpio::new(&ctree_provider, 32 + 10, 0x4002_2800)
    });

    {
        let mut gpio = crate::kernel::GPIO.sync_lock();
        gpio.register_gpios(ga.into());
        gpio.register_gpios(gb.into());
        gpio.register_gpios(gc.into());
        gpio.register_gpios(gd.into());
        gpio.register_gpios(ge.into());
        gpio.register_gpios(gf.into());
        gpio.register_gpios(gg.into());
        gpio.register_gpios(gh.into());
        gpio.register_gpios(gi.into());
        gpio.register_gpios(gj.into());
        gpio.register_gpios(gk.into());
        drop(gpio);
    }

    //Setup the clocks of the usart to be the sysclock
    let mut r = rcc_mod.sync_lock();
    for i in 0..7 {
        r.set_usart_mux(i, 1);
    }
    drop(r);

    {
        let mut gpio = crate::kernel::GPIO.sync_lock();
        let mg = gpio.module(0);
        drop(gpio);
        let gpioa = mg.sync_lock();
        let uart_tx = gpioa.get_pin(9);
        let uart_rx = gpioa.get_pin(10);
        drop(gpioa);

        let mut serials = crate::kernel::SERIAL.sync_lock();
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4001_1000,
                    ctree.get_ref(5 * 32 + 4),
                    [uart_tx, uart_rx],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4000_4400,
                    ctree.get_ref(4 * 32 + 17),
                    [None, None],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4000_4800,
                    ctree.get_ref(4 * 32 + 18),
                    [None, None],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4000_4c00,
                    ctree.get_ref(4 * 32 + 19),
                    [None, None],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4000_5000,
                    ctree.get_ref(4 * 32 + 20),
                    [None, None],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4001_1400,
                    ctree.get_ref(5 * 32 + 5),
                    [None, None],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4000_7800,
                    ctree.get_ref(4 * 32 + 30),
                    [None, None],
                )
            })
            .into(),
        );
        serials.register_serial(
            LockedArc::new(unsafe {
                crate::modules::serial::stm32f769::Usart::new(
                    0x4000_7c00,
                    ctree.get_ref(4 * 32 + 31),
                    [None, None],
                )
            })
            .into(),
        );
        drop(serials);
    }

    {
        let timer = unsafe {
            crate::modules::timer::stm32f769::TimerGroup::new(
                ctree.get_ref(5 * 32 + 0),
                0x4001_0000,
            )
        };
        let timer = crate::modules::timer::Timer::Stm32f769(LockedArc::new(timer));
        let mut timers = crate::kernel::TIMERS.sync_lock();
        timers.register_timer(timer);
    }

    {
        use crate::modules::serial::SerialTrait;
        if let Some(s) = crate::kernel::SERIAL.take_device(0) {
            let serial_setup = s.setup(115200);
            if serial_setup.is_ok() {
                let t = s.convert(
                    |a| a.make_text_display(),
                    |_t| {
                        // The console is never returned to the handler
                    },
                );
                crate::common::VGA.sync_replace(Some(t));
            }
        }
    }

    let fmc_clock = ctree.get_ref(3 * 32);
    let mut fmc =
        unsafe { crate::modules::memory::stm32f769::SdramController::new(0xa000_0000, fmc_clock) };
    let sdram = fmc.setup_sdram();
    {
        let mut hm = super::HEAP_MANAGER.sync_lock();
        hm.init(1, sdram.as_ptr() as usize, sdram.len());
    }

    let ltdc_clock = ctree_pll.get_pll_reference(2).unwrap();

    if ltdc_clock.set_vco_frequency(195_000_000).is_ok()
        && ltdc_clock.set_post_divider(2, 3).is_ok()
    {
        ltdc_clock.enable_clock(2);

        let mut gpio = crate::kernel::GPIO.sync_lock();
        let mj = gpio.module(9);
        let mi = gpio.module(8);
        drop(gpio);
        let gpioi = mi.sync_lock();
        let gpioj = mj.sync_lock();

        let lcd_backlight = gpioi.get_pin(14).unwrap();
        let lcd_reset = gpioj.get_pin(15);

        drop(gpioi);
        drop(gpioj);
        drop(mi);
        drop(mj);

        let panel = Some(
            crate::modules::video::mipi_dsi::DsiPanel::OrisetechOtm8009a(LockedArc::new(
                crate::modules::video::mipi_dsi::OrisetechOtm8009a::new(
                    lcd_reset,
                    Some(lcd_backlight),
                ),
            )),
        );

        let dsi_config = crate::modules::video::mipi_dsi::MipiDsiConfig {
            link_speed: 500_000_000,
            num_lanes: 2,
            vcid: 0,
        };

        let dsi_byte_clock = ctree_pll.get_pll_reference(0).unwrap().get_ref(2);
        let dsi_clock1 =
            crate::modules::clock::ClockRef::Mux(ctree_pll.get_clock_mux(0).unwrap().clone());

        let dsi = unsafe {
            crate::modules::video::mipi_dsi::stm32f769::Module::new(
                &ctree_provider,
                [&dsi_byte_clock, &dsi_clock1],
                None,
                0x4001_6c00,
            )
        };

        if let Ok(display) = dsi.enable(&dsi_config, panel) {
            let mut console = display.make_console();
            crate::modules::video::TextDisplayTrait::print_char(&mut console, 'X');
            //let mut displays = kernel::DISPLAYS.lock();
            //displays.register_display(display);
        }
    }

    crate::main()
}
