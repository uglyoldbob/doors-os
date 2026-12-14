//! Code for operating the gdbstub
//!
//! The [`x86`] submodule holds the register layouts shared with the rest of the
//! kernel (the scheduler uses them to read and write the saved register state of
//! a task), so it is compiled in for every x86 machine whether or not the
//! gdbstub is enabled. The stub itself is only built when the kernel
//! configuration enables it.

#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
pub mod x86;

/// The gdbstub target and the loops that service a connected debugger
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
mod runner;

/// What the processor's trap handlers do while a debugger is attached
///
/// This is the other half of the stub: [runner] answers the debugger, and this answers the cpu. It is
/// separate because the code on that side has to be reachable from the exception entries in
/// [crate::boot], which cannot see anything the stub's own crate is not offering.
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
pub mod trap;

/// The entry points for running the gdbstub, if it is enabled in the kernel
/// configuration
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
pub use runner::{run, sync_run};

/// The tcp entry point for running the gdbstub, which exists only when the network stack is built
/// as well as the stub.
#[doors_macros::config_check_equals_attr(network, "true")]
#[doors_macros::config_check_equals_attr(gdbstub, "true")]
pub use runner::run_tcp;
