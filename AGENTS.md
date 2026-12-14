# Notes for AI agents: building and running Doors OS with `builder`

Doors OS is not built directly with `cargo`. It is built through a two-stage pipeline:

1. **`builder/`** — a small Rust program that *generates* a `CMakeLists.txt` (plus a few
   supporting config files) from a declarative TOML machine config.
2. **CMake/Make** — the generated build system actually invokes `cargo`, `grub-mkrescue`,
   `grub-mknetdir`, the emulators, etc.

`builder` never compiles the kernel itself. If you are looking for "the build command",
the real answer is "regenerate the CMake files, then run the right `make` target".

Source of truth: `builder/src/main.rs` (config schema + generator),
`builder/src/{qemu,bochs,virtualbox}.rs` (per-emulator rules).

---

## Quick start (from the repository root)

```sh
# 1. Generate the build system for a machine/emulator combo
cargo run -p builder -- --name configs/pc64_qemu.toml

# 2. Configure (in-source!) and build + boot
cmake .
make run
```

Everything must be run **from the repository root**. `builder` hardcodes relative paths
(`./kernel`, `./user`, `./build/iso`, `./local_config.toml`, `./CMakeLists.txt`), and the
CMake build is **in-source** — `Makefile`, `CMakeFiles/`, `CMakeCache.txt` land in the repo
root (all gitignored).

`make help` prints the full list of generated targets.

---

## The two config files (easy to confuse)

| File | Role | Committed? |
| --- | --- | --- |
| `configs/<machine>.toml` | **OS/machine config** — passed via `--name`. Selects kernel machine, disk image type, emulator. | yes |
| `local_config.toml` | **Host config** — machine-specific binary paths, serial ports, network devices. Path is hardcoded; there is no flag for it. | no (create your own) |

`--name` is a *path*, resolved relative to the current directory, so pass
`configs/pc64_qemu.toml`, not `pc64_qemu`. If the file is missing, `builder` prints the
valid entries in that directory; if `local_config.toml` is missing it writes a file full of
placeholder paths (`./optional/example/qemu/path/here`, `./example/grub/source`, ...) and
uses it. **Those placeholders are not valid** — fill them in after the first run.

`configs/` currently provides: `pc32_{bochs,qemu,virtualbox,pxe}`,
`pc64_{bochs,qemu,virtualbox,pxe}`, `pc64_qemu_nonet`, `stm32f769i-disco`.

### OS config shape (`DoorsConfiguration`)

```toml
kernel_machine = "x86_64-unknown-none"   # cargo target used to build the kernel
user_machine   = "x86_64-unknown-doors"  # cargo target used to build user programs
kernel_path    = "x86_64-unknown-none"   # target/ subdir the disk image copies from
disassembly    = true

[kernel_config]                          # forwarded verbatim to kernel/config.toml
machine_name = "pc64"
acpi = true
gdbstub = false        # true => kernel gdbstub: serial (`make gdb`), or tcp:1234 when network is on
mm_debug = false
test = false           # true => the self-test kernel variety
network = true         # must be true whenever a network module is listed
net_frame_prints = false # true => dump every sent/received frame; see the note below
modules = ["hpet", "pci", "intelpro1000"]

[disk.unique.Cd]                         # or [disk.unique.Network]
kernel_path = "./build/iso/boot/kernel"

[disk.common]
output = "cd64.iso"
disk_label = "DoorsOS"
config_files = [["grub2.lst", "./build/iso/boot/grub/grub.cfg"]]
# grub_config = "grub2pxe.lst"           # optional override of the generated grub.cfg

[target.config]
net_devs = [0]         # indices into local_config.toml [[net_devs]]
serial_ports = [0, 2]  # indices into local_config.toml serial_ports

[target.emulator.Qemu]                   # or .Bochs / .VirtualBox / .None (no run rules)
```

Note the indirection: `[target.config]` selects *indexes* into the host's device lists, so
the same machine config works on different hosts. Emulator-specific structs
(`Qemu`/`Bochs`/`VirtualBox`) currently carry no fields.

`modules` entries have dependencies, and the kernel will not build if they are not satisfied:
`intelpro1000` is a PCI driver, so it needs `pci` (enforced by `module_requires!`, which emits a
`compile_error!`), and it lives under `modules::network`, which is gated by the `network` config
flag rather than by `modules`. So `intelpro1000` requires both `pci` and `network = true`.

`net_frame_prints` is read at compile time (`config_check_equals!` expands to `true`/`false`), so
flipping it takes a kernel rebuild rather than a run-time switch. It gates only the once-per-frame
dumps — the hex dump of every received frame, and the `Ip4 header` / `QUEUED A PACKET TO SEND` /
`Sending a packet of N bytes` lines on transmit — which cost in proportion to traffic because the
receive loop is the code doing the writing. The rest of the network logging stays on the run-time
`DEBUG_PRINT` flag, which `kernel/src/main.rs` turns on unconditionally.

The schema lives in `doors_macros/src/config.rs` (`KernelConfig`), included by both the builder and
`kernel/build.rs` through `doors_macros::define_config!()`, so a new key is a new field there. Give
it `#[serde(default)]` if the `configs/*.toml` files should not all have to spell it out.

---

## What running `builder` writes

| Path | Notes |
| --- | --- |
| `CMakeLists.txt` | **Generated. Never hand-edit** — your edits vanish on the next run. Edit `builder/src/` instead. |
| `kernel/config.toml` | Generated from `[kernel_config]`; the kernel's own `build.rs` reads it. Gitignored. |
| `kernel/.vscode/settings.json` | Sets `rust-analyzer.cargo.target` to `kernel_machine`. |
| `gdb_config.gdb`, `gdb_stub.gdb` | QEMU / VirtualBox gdb scripts. |
| `bochs_config.txt` | Bochs config. |
| `./ready_kernel` etc. | **Deleted** on purpose (see the clean gotcha below). |

Because `CMakeLists.txt`, `Makefile`, `CMakeFiles/`, `CMakeCache.txt`, `kernel/config.toml`
and `disassemble.txt` are all gitignored, a freshly cloned repo has **no build system at
all** until you run `builder` + `cmake .`. Conversely, a `CMakeLists.txt` sitting in the
tree is *stale* and was generated for some other config — do not trust it as evidence of
how the current config builds (e.g. the one in the working tree is a `thumbv7em` / PXE /
no-emulator config, while the leftover root `Makefile` still advertises `run`/`debug`/`gdb`
targets from an earlier QEMU run).

---

## Generated make targets

Always present: `kernel`, `user`, `boot_disk`, `disassemble`, `fmt`, `stack`,
`kernel_clippy`, `kernel_fmt`, `kernel_expand`, `kernel_volatility3_symbols`,
`user_clippy`, `user_fmt`, `rust_compiler`.

Emulator-dependent:

| Target | QEMU | Bochs | VirtualBox | None |
| --- | --- | --- | --- | --- |
| `run` | yes | yes (also needs `debug_symbols_kernel`) | yes | – |
| `debug` | yes (`-s -S`, waits at gdb :1234) | – | yes (`--dbg --debug`) | – |
| `debug2` | `gdb -x gdb_config.gdb` | – | – | – |
| `gdb` | `gdb -x gdb_stub.gdb` | – | `gdb -x gdb_config.gdb` | – |

`run`/`debug`/`gdb` `DEPENDS` on `boot_disk` (and usually `disassemble`), so a single
`make run` builds the kernel, userland and the ISO for you. There is no `buildscript`
target any more despite what `README.md` says — re-run `cargo run -p builder -- --name ...`
to regenerate.

Kernel (`cargo +nightly build --release --target <kernel_machine>`) and userland
(`cargo build --release --target <user_machine>`) are built as custom targets in
`./kernel` and `./user`; both crates are excluded from the root workspace and pin their own
toolchains (`kernel/rust-toolchain.toml` → nightly, `user/rust-toolchain.toml` →
`doors-user`, a locally built toolchain created by `make rust_compiler` from `./rust`).

---

## Gotchas worth knowing before you debug a build

- **Interrupt state is saved and restored, never assumed.** `IrqGuarded*::access()`/`sync_access()`
  and `SystemTrait::disable_interrupts_for()` read whether interrupts are open (via
  `SystemTrait::interrupts_enabled()`) and only re-enable them if *they* closed them. They used to
  call `enable_interrupts()` unconditionally on exit, which opened interrupts inside an outer
  critical section - and inside an interrupt handler, whose frame arrives with IF clear. Every
  `print!` went through the serial guard, so every print could reopen interrupts at an arbitrary
  point; a pending tick landing there spins forever on a controller lock held by what it
  interrupted, which is the silent early-boot wedge this used to be (measured at roughly 1 boot in 5
  for the 32-bit kernel under concurrent QEMU runs; never at idle, which is why it hid for so long).
- **`builder` forces a clean rebuild.** It deletes `ready_kernel`/`ready_user`; those are
  custom-command outputs whose recipe runs `cargo clean` in `./kernel` and `./user`. So the
  first `make` after any `builder` run is a full rebuild, by design.
- **After switching `--name` to another machine, clean *all* of `./kernel/target`.** Switching
  rewrites `kernel/config.toml`, and `kernel/build.rs` feeds its `machine_name` to
  `--cfg kernel_machine`, which is what gates the serial driver (`kernel/src/modules/serial/mod.rs`).
  If a stale artifact survives, the serial driver is compiled out of the new build and the run
  produces a 0-byte `serial.log`: kernel output has exactly one destination, the `VGA` handle, which
  only becomes the serial port part way through boot (`serial_interrupts()`), so anything that goes
  wrong before then is invisible to headless testing. A plain `cargo clean` is what the `make` rules
  do (see the note above), so the hand-rolled build loop has to do it explicitly.
- **`variable.rs:306 ... assertion failed: !self.head.is_none()` is a kernel bug, not a build-cache
  artifact.** That assert is `Locked<HeapManager>::run_alloc` - which is the `GlobalAlloc` - running
  with `head` still `None`, meaning an allocation happened before `HEAP_MANAGER.init_memory(10)` in
  `start_common1`. It is deterministic per build but does not track the source: one full `cargo clean`
  build of a tree passed a 430 s network run, and the next full `cargo clean` build of the *same*
  tree panicked on every boot. A pass after cleaning is luck, not a cure. The panic now announces
  itself on the serial line as `KERNEL PANIC <file>:<line> Message: ...`, because the panic handler
  writes straight to com1 rather than through the transmit queue (which needs an interrupt to drain,
  and a panic never returns to let one fire), so grep the log for that before blaming the harness.
- **`builder` with a VirtualBox target has side effects outside the repo.** Its
  `build_config` immediately shells out to `VBoxManage`: it `unregistervm doors-os-64
  --delete`s and recreates the `doors-os-64` VM and reconfigures uarts/NICs/storage on
  every run. Do not run it casually on someone's machine.
- **Serial/network indices are host-specific.** If you change `local_config.toml` list
  order, every `configs/*.toml` pointing at those indexes silently changes meaning.
- **Three different debug paths for QEMU.** `make debug` + `make debug2` attach gdb to QEMU's
  gdbserver (`:1234`); `make gdb` attaches to the *kernel's own* gdbstub, which is exposed
  as a `TcpServer` serial port (`:12345`) and requires `gdbstub = true` in `[kernel_config]`.
  That serial stub is only spawned when `network = false`. With the network on, the stub is served
  instead by the kernel's own tcp stack on port `1234` of the hardcoded address `11.11.11.12`
  (`gdbstub::run_tcp`), so `make gdb`'s `target remote :12345` then connects to a port nobody is
  talking on. Reach the tcp stub through a tap on `11.11.11.0/24`, or by hand with
  `-netdev user,net=11.11.11.0/24,host=11.11.11.1,hostfwd=tcp:127.0.0.1:1234-11.11.11.12:1234`
  and `target remote 127.0.0.1:1234`. `configs/pc32_qemu.toml` sets `gdbstub = true`, and
  `configs/pc64_qemu_gdb.toml` (tcp) and `configs/pc64_qemu_gdb_serial.toml` (serial) are
  ready-made for the two transports; the plain pc64 qemu configs leave the stub off.
  `gdbstub_tcp_test.sh` drives the tcp setup headlessly (attach, threads, registers, memory,
  breakpoint insert and undo, `continue`, reconnect) and checks the serial log for a panic after each
  session.
- **A debugger stop is a trap holding its own context, or a snapshot of one that cannot be held.**
  `continue`/`vCont` put gdbstub into its Running state and the trap side reports into it; the whole
  arrangement is in `kernel/src/gdbstub/trap.rs`, and it is worth reading before changing anything on
  either side. In short: the `#BP`/`#DB` entries (`boot64`/`boot32`) are naked asm that save the
  register set the cpu did not, and the handler either *holds* that context - it stays inside the
  handler, yielding with the interrupt flag open, until the debugger resumes it, and the frame it left
  is what the stub reads and writes, so `bt` and `set $rax` really work - or, where holding is not
  sound, records a *snapshot* and steps the context past the trap instruction. Holding is refused for
  three kinds of context: one holding a spin lock (`common::preempt_get`, since only it can release
  the lock the debugger needs), one inside an interrupt handler (`common::irq_depth`, because its
  acknowledgement at the controller is written at the end of the handler and a handler that never ends
  leaves the line in service), and the context carrying the session itself, recorded by
  `trap::session_start` - over tcp that is the async executor, which is also what pumps the
  connection, so parking it ends the debug session. `info threads` labels the difference
  ("stopped for debugger" versus "snapshot only, not held") via `ThreadExtraInfo`.
- **A breakpoint on a context the stub cannot hold means a resume cannot always be honoured, and the
  session stays up anyway.** When gdb is stopped on a breakpoint and told to continue, it first removes
  that breakpoint and asks for a single step past it. If the context is only a snapshot there is no
  register set to set the trace flag in, so `MultiThreadResume::resume` logs that the step could not
  be carried out and the Running loop reports it as completed (`DoorsTarget::unheld_step`) rather than
  failing the packet: refusing ends the session over something the debugger asked for on its own
  initiative. Stepping a genuinely held context does work, through the trace flag.
- **Resuming a context that is sitting on a breakpoint steps it over that breakpoint**, never returns
  onto the `0xCC`: the displaced byte goes back, the trace flag is raised, and the debug exception that
  follows puts the trap instruction in again (`trap::step_over` and the `STEPPING` table in
  `trap::debug`). The breakpoint table lives in `trap.rs`, not in the target, and is lock free for the
  same reason the trap byte is cached: the handlers may not lock anything. `trap::session_end` puts
  every patched instruction back and releases everything held; every session loop calls it, and
  `DoorsTarget`'s `Drop` does too. Without that, a debugger that vanished mid-session would leave
  `0xCC` in kernel text and a context spinning in its own exception handler.
- **Scheduler threads may never run, which is why the holding path is hard to demonstrate.** A tick
  that finds the running context holding a spin lock declines to switch at all, and the async executor
  holds its own spin locks for the whole of a polling pass - so on a machine with a busy network stack,
  where a task keeps itself runnable, no thread is ever switched to. The idle path used to have the
  same problem permanently (`GlobalExecutor::run` called `idle_if` with both its locks held, so a tick
  over a halted executor always dismissed itself and nothing but a device interrupt could run again);
  it now decides under the locks and halts without them. `main.rs` spawns `debugger_worker_thread`
  when the stub is built, purely so a debugger has a parkable target outside the session's own
  context, and it prints once when it first runs - if that line is absent from the serial log, threads
  are still being starved and any expectation of stopping one is moot. `gdbstub_tcp_test.sh` therefore
  aims its live breakpoint at the scheduling tick rather than at a thread.
- **Per-connection tcp memory is tight, so queue counts are not free.** `SEND_QUEUE_SIZE` and
  `RECEIVE_QUEUE_SIZE` in `modules/network/tcp.rs` are element counts of a `crossbeam` array queue,
  whose slots carry an atomic stamp beside the value, so an element costs 16 bytes, and all three
  queues of a connection are allocated when it opens. The current 8192 + 4096 is ~192 KB per
  connection; the 32768 + 32768 it used to be is ~1 MB, which the backing allocator cannot always
  produce on the `-m 8` machines the qemu line asks for, and the failure surfaces mid-session as an
  allocation panic (`KERNEL PANIC .../alloc.rs:...`). `SEND_QUEUE_SIZE` has to stay above twice
  `GDB_PACKET_BUFFER_SIZE` in `gdbstub/runner.rs`, because the stub escapes its replies as it writes
  them and a byte the send queue refuses ends the session.
- **A suspended task's registers are only honest for a task that has never been switched away from.**
  A task the stub has *stopped* is the exception: its registers come from the `trap::TrapFrame` its own
  exception entry left, which is exact and is also what the epilogue restores, so writes to it take
  effect. For every other task the old limitation stands: `Context::stack_read`/`stack_write`
  (`scheduler/x86_64.rs`, `scheduler/x86.rs`) use offsets measured
  from the saved stack pointer, which is the frame `Task::new` builds and `thread_wrapper` /
  `irq_finisher` unwind. In a task a tick did preempt, the same register block sits above the scheduler
  and timer frames that led to the switch, so its distance from the saved pointer depends on how the
  compiler laid out those calls. Both accesses are bounds checked against the task's own stack and fail
  rather than reaching past it - before that, a debugger writing registers could corrupt the heap the
  stack came from and take the machine down, and reads returned unrelated memory.
- **Disk-image prerequisites.** CD images need `grub-mkrescue` (+ `xorriso`, `mtools`) and
  `rust-strip` on `PATH`; PXE/network images need `grub-mknetdir` and a valid `grub_source`
  in `local_config.toml` (e.g. `/usr/lib/grub/i386-pc`). Network images also need
  `tftp_base` for `make boot_disk_deploy`.
- **QEMU is launched with `-m 8`** (8 MB) and a hardcoded `-device e1000`; `tap` netdevs
  need an existing tap device and `/etc/qemu-ifup`, so use a `*_nonet` config when you just
  want a quick boot.
- **Config parse failures are noisy.** A schema mismatch prints `Need to check in path ...`
  and then panics with `Invalid kernel configuration`; a missing file prints the directory
  listing. Read the printed listing rather than guessing config names.
- **Windows paths are only half-supported.** The network (`PXE`) disk builder hits
  `todo!()` on Windows; CD images on Windows are produced by `cargo run --bin imager`
  instead of `grub-mkrescue`. On Windows there is normally no `make`: configure with
  `cmake .` and build a target with `cmake --build . --target <name> --config Release`.
- **A `tap` netdev silently makes `run` unbootable on a host with no tap device.** The
  generated QEMU line uses whatever `net_type` the referenced `[[net_devs]]` entry has. To
  boot by hand without one, replace the netdev with slirp: `-netdev user,id=u1 -device
  e1000,netdev=u1`.
- **Network init is slow, not hung.** The pro/1000 driver resets the device with
  `yield_delay` loops of 20 000 raw yields each, interleaved with every other task, so on
  QEMU the driver only reaches `EEPROM DETECTED` roughly 40 s after `The irq line is`. A
  boot test that is killed after half a minute looks like a dead driver when it is not.
- **Kernel `print!` goes to the serial log, so headless boot testing works.** Run QEMU with
  `-display none -serial file:serial.log` and read that file (give the `-D` log a *different*
  path: on Windows the second open of the same file fails and QEMU exits immediately).
  To prove the NIC really did
  something, add `-object filter-dump,id=d0,netdev=u1,file=out.pcap` (a captured frame means
  DMA and transmit work) and `-trace enable='pci_cfg_*',file=cfg.trace` for config-space
  traffic. The legacy `-device e1000` model has no MMIO trace events, so register values can
  only be read from the driver's own `dump_registers` output, which needs debug printing on.

---

## Minimal loop for iterating on kernel code

```sh
cargo run -p builder -- --name configs/pc64_qemu.toml   # only when config/build rules change
cmake .                                                 # re-configure after builder
cd kernel && cargo +nightly build --release --target x86_64-unknown-none --bin kernel
                                                        # fast check without a full clean
make boot_disk && make run                              # or: make debug / make gdb
make disassemble    # -> disassemble.txt
make stack          # -> stack.txt
```

Serial output from the emulator is written to `serial.log` / `serial2.log` (or exposed on
TCP `12345`) according to `local_config.toml` — that is where kernel `print!` output goes,
and it is the first place to look when a boot fails silently.
