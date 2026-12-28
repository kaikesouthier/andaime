# Linker scripts, start-up code, Rust without std, device trees

These files describe the hardware. A wrong one often builds without a word, so look at the result, not at the source.

## Linker script (`.ld`, `memory.x`)

- Sizes and addresses come from the data sheet of the exact part: letters in the name mean the flash size. RAM often
  lies in several banks, and DMA may not reach all of them. See the bus table before you put a buffer there.
- With `--gc-sections` the vector table needs `KEEP(*(.isr_vector))`, or it is thrown out and the chip starts into
  nothing.
- `.data` has two addresses: `> RAM AT > FLASH`. The start code copies it from `LOADADDR(.data)`.
- Behind a bootloader: `ORIGIN` is the start of the slot plus the image header, `LENGTH` ends before the trailer, and
  `VTOR` points to the new table (M0 has no `VTOR`: see the manual). If `main` runs but no interrupt arrives, look here.
- Values that must survive a reset go into a `NOLOAD` section. After power-on it holds garbage, so give them a magic
  number and a checksum.
- Let the linker refuse what does not fit, with the names of your script:
  `ASSERT(_estack - _ebss >= 0x800, "less than 2 KB left for the stack")`. Add `-Wl,--orphan-handling=warn` to see
  sections without a place.

Look at the result:

```sh
arm-none-eabi-objdump -h fw.elf      # .data: VMA in RAM, LMA in flash. Table: at the start of flash or slot
arm-none-eabi-objdump -s -j .isr_vector fw.elf | head -5   # word 1: top of the stack, word 2: Reset_Handler + 1
arm-none-eabi-nm --size-sort -S fw.elf | tail -20          # the largest things
```

`objdump -s` prints bytes in memory order: `00500020` is 0x20005000.

## C without a standard library

- With `-ffreestanding` too, GCC calls `memcpy`, `memmove`, `memset` and `memcmp`. If you write them yourself, compile
  that file with `-fno-tree-loop-distribute-patterns`, or `memset` may be turned into a call of itself.
- Until `.data` is copied and `.bss` is cleared, use no static variable.
- C++: call the constructors (`__libc_init_array()`) before `main`. Build with `-fno-exceptions -fno-rtti`.

## Rust without `std`

- Target: M0 `thumbv6m-none-eabi`, M3 `thumbv7m-none-eabi`, M4 and M7 `thumbv7em-none-eabi`, M33
  `thumbv8m.main-none-eabi`. The ending `eabihf` only for a chip that has an FPU. The first ESP32, S2 and S3 are Xtensa
  and need the maker's toolchain.
- The link argument `-Tlink.x` must come from `.cargo/config.toml` or from `build.rs`, once. Check with
  `cargo size --release -- -A`: `.vector_table` lies at the start of flash.
- `build.rs` prints `cargo:rerun-if-changed=memory.x`, or the build goes on with the old sizes.
- In `cortex-m-rt` a fault or an interrupt without a handler ends in an endless loop. For the field write a panic
  handler and a `HardFault` handler that save the reason and reset.
- Release builds do not check for overflow. Use `checked_`, `saturating_` or `wrapping_` on purpose, or set
  `overflow-checks = true` in `[profile.release]` if it fits.
- Shared with a handler: atomics, or `critical_section::Mutex<RefCell<Option<T>>>`. No `static mut`: edition 2024
  refuses references to it. `thumbv6m` has only `load` and `store`; the rest comes from `portable-atomic`.
- Exactly one crate gives the critical section, chosen by the program and never by a library. `cortex-m` with
  `critical-section-single-core` is wrong on a chip with two cores.
- Host tests: `#![cfg_attr(not(test), no_std)]` in the library, then `cargo test --lib --target host-tuple` (Rust 1.91
  and newer; before that name the host's target). Without `--target` the tests are built for the chip and cannot run.

## Device tree (`.dts`, `.dtsi`, overlay)

- Three things must fit: `compatible` is letter for letter the text in the driver and in its binding, the number after
  `@` is the first address in `reg`, and `status = "okay"` (or no `status`).
- Change a board in its own file through `&label { ... };`. A change in the shared `.dtsi` changes all its boards.
- How many cells `reg`, `interrupts` and `clocks` have is said by the parent or the controller. With Arm's GIC
  `<0 n flags>` counts from the first shared interrupt: n is the number in the manual minus 32.
- `GPIO_ACTIVE_LOW` belongs into the tree. The code then sets 1 for "on". Turned round in both places it is wrong.
- Look for each pin you use in the whole final tree. Two active nodes with the same pin give no error in the build.
- Linux: `make CHECK_DTBS=y <vendor>/<board>.dtb`, and for a new binding `make dt_binding_check DT_SCHEMA_FILES=<file>`.
  No new warnings with `W=1`; compare with the run before your change. See the result with
  `dtc -I dtb -O dts <board>.dtb`.
- Zephyr: read `build/zephyr/zephyr.dts`, not your overlay. If `boards/<board>.overlay` exists, `app.overlay` is not
  read. The build prints `Found devicetree overlay:` for each one it took. After a change build with `-p always`.
- Zephyr, `undefined reference to __device_dts_ord_...`: the node is disabled, or the driver's Kconfig option is off.

Sources (2026-12): sourceware.org/binutils/docs/ld, gcc.gnu.org/onlinedocs/gcc/Standards.html, docs.rs/cortex-m-rt,
doc.rust-lang.org (cargo, rustc), docs.kernel.org/devicetree/bindings, docs.zephyrproject.org/latest/build/dts.
