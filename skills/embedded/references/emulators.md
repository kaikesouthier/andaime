# Running firmware without a board

See first what is there: `command -v qemu-system-arm renode simavr qemu-system-riscv32 qemu-system-avr`. If there is
none and you may not install one, do the host tests and the build, and write "not run" in the report.

## Which one

| You want to test | Use | Shows |
|---|---|---|
| arithmetic, state machines, parsers | the host, with sanitizers | nearly all logic |
| start-up, linker script, tasks, interrupts | QEMU, a machine with the same core | that it boots and runs |
| drivers of a known board | Renode | register use, buses, pins as simple levels |
| ESP32, S3, C3 | the maker's QEMU: `idf.py qemu monitor` | boot, partitions, updates, fuses |
| ATmega | `simavr`, or `qemu-system-avr` (only serial port and 16-bit timers) | logic, serial output |
| Zephyr application | `native_sim` | logic with the kernel |

On the host `int` has 32 bits, on AVR 16, so overflow there does not show in a host test. In `native_sim` no time passes
while code runs: a loop that waits for a flag without sleeping never ends.

The ESP32 emulator has no Wi-Fi, Bluetooth, USB, I2C, I2S, RMT, general SPI or GPIO matrix (2026-12). For a network it
offers an Ethernet device that the real chip does not have.

## QEMU for Cortex-M

```sh
timeout 30 qemu-system-arm -M lm3s6965evb -nographic -semihosting-config enable=on,target=native \
  -d guest_errors,unimp -D qemu.log -kernel fw.elf </dev/null | tee run.log
echo "exit ${PIPESTATUS[0]}"     # bash. 124: it hung
```

- Read `qemu.log`. `guest_errors` are accesses to registers that do not exist, `unimp` names a device that is not
  modelled: what your driver did there is not tested.
- It must end by itself with a result. In the test build only, call semihosting: C with newlib `--specs=rdimon.specs`,
  Rust `cortex_m_semihosting::debug::exit`. The same call on a real chip without a debugger ends in a fault, so it must
  not be in the image you ship.
- RISC-V `-M virt`: write `0x5555` to address `0x100000` for success, `(code << 16) | 0x3333` for failure.
- Exit code 0 proves nothing alone. With an older newlib `exit(1)` arrives as 0, and with `-no-reboot` QEMU also ends
  with 0 when a crash resets the chip. Ask for the exit code and for a last line such as `ALL PASSED`.
- Debug: add `-s -S`, then in gdb `target remote :1234`.

| Machine | Core | Code / data memory | Missing, among others |
|---|---|---|---|
| `lm3s6965evb` | M3 | 256K at 0 / 64K at 0x20000000 | second I2C, PWM, flash writing |
| `mps2-an385`, `-an386`, `-an500` | M3, M4, M7 | 4M at 0 / 4M at 0x20000000 | flash: code lies in RAM |
| `netduinoplus2`, `olimex-stm32-h405` | M4F, STM32F405 | 1M at 0x08000000 / 128K at 0x20000000 | GPIO, I2C, DMA, flash writing, watchdog |
| `microbit` | M0, nRF51 | 256K at 0 / 16K at 0x20000000 | watchdog, I2C, SPI, ADC, radio |

For a Cortex-M33 there is `mps2-an505`.

- Memory limits are only tested if the linker script holds the sizes of the real chip. With the 4M of `mps2` everything
  fits, and as its code lies in RAM, a write through a null pointer goes through quietly.
- To test a watchdog take `lm3s6965evb` or `mps2`. Prove both: it resets when one task stops, and it does not during the
  longest normal work.
- `-icount shift=5` makes runs repeatable: one instruction each 32 ns. That is not the timing of the chip, so QEMU never
  proves timing.

## Renode

A test file, run with `renode-test fw.robot`:

```robotframework
*** Test Cases ***
Starts And Answers
    Execute Command           mach create
    Execute Command           machine LoadPlatformDescription @platforms/boards/stm32f4_discovery-kit.repl
    Execute Command           sysbus LoadELF @${CURDIR}/../build/fw.elf
    Create Terminal Tester    sysbus.usart2    timeout=5
    Start Emulation
    Wait For Line On Uart     ready
    Write Line To Uart        version
    Wait For Line On Uart     fw 1.4
```

- Timeouts are seconds of the emulated machine, not of your clock.
- The runner adds the set-up itself (1.15 to 1.17), so the file needs no `*** Settings ***` block.
- In the log, `WriteDoubleWord to non existing peripheral at 0x...` is a part that is not modelled, or a wrong address
  in your code. Decide which.
- Flash is plain memory in most models. Erasing, pages and wear need your own test (`updates.md`).
- See what is modelled in `platforms/cpus/<chip>.repl` before you write the test.

## PlatformIO

`test_testing_command` in `platformio.ini` starts the emulator, and `pio test -e <env> --without-uploading` runs it. For
`uno`: `platform_packages = platformio/tool-simavr`, `test_speed = 9600`, and the command
`${platformio.packages_dir}/tool-simavr/bin/simavr -m atmega328p -f 16000000L ${platformio.build_dir}/${this.__env__}/firmware.elf`.
Tests of pure logic go into an environment with `platform = native`.

## What no emulator shows

Pull-ups and wiring, noise on inputs, analog values, exact timing and jitter, current, brown-out, heat, radio, and the
errata of the chip. Name in the report those that your change touches.

Sources (2026-12): qemu.org/docs/master/system/arm/, github.com/espressif/esp-toolchain-docs, renode.readthedocs.io,
docs.platformio.org/en/latest/advanced/unit-testing/simulators/, docs.zephyrproject.org (native_sim).
