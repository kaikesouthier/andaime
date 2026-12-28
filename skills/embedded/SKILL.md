---
name: embedded
description: Firmware for Arduino, ESP32, STM32, RP2040, Zephyr. For changes to drivers, interrupts, pins, linker scripts, device trees or updates in the field.
metadata:
  for: "*.ino *.dts *.dtsi *.ld platformio.ini"
---
# Embedded

You will hardly ever have the board. The work is: facts from the maker's papers, a clean build for the real chip, tests
on the host and in an emulator, and an honest list of what only the board can show.

## 1. Facts first

- Note chip, core, flash, RAM and clock. Board setting, linker script and data sheet must agree: a script with too much
  RAM builds well and crashes later.
- Take register addresses, bits, commands and timings from the data sheet or the maker's header, never from memory. Name
  document and section beside the number, and look into the errata too. Cannot find it? Say so; do not write a likely
  number.
- I2C addresses are printed with 7 or 8 bits; know which one the library takes (`references/chips.md`).

## 2. Interrupts and shared data

- `volatile` does not make an access whole. A value wider than the core's word, `x++` and `REG |= bit` are several
  steps, and an interrupt fits in between. Do them with interrupts off for these few lines, then restore the state from
  before, not simply "on". With two cores you also need a spinlock.
- A handler takes the data, clears the flag, and hands over by a flag or a queue. It does not wait, print or allocate.
- Many flags are cleared by writing 1. There `REG |= FLAG` clears every other waiting flag too: write `REG = FLAG`. If
  control bits share the register (`ADCSRA` on AVR), that would clear them: write `REG = (REG & ~ALL_FLAGS) | FLAG`.
  Some chips want a 0, so read the register's page. Clear at the start of the handler; as its last line it can make the
  handler run twice.

## 3. Time

- Write `(uint32_t)(now - start) >= wait`. `now >= start + wait` fails when the counter wraps (milliseconds: after 49
  days). Test it with `start` just before the wrap.
- Each wait for hardware ends: a limit, then an error that the caller handles. Test with the sensor missing.
- A device that was reset in the middle of an I2C read can hold SDA low for good. If SDA is low before the bus starts,
  send up to nine clock pulses.

## 4. Memory

- Small chips: buffers static, no heap after start-up, no recursion, no arrays of variable length. With a network stack
  the heap is normal: check each result and watch the largest free block, not only the sum.
- The size report leaves out stack and heap. For the stack add up the deepest path of calls and the handlers
  (`-fstack-usage` gives each function), or measure at run time how much was never used.
- Report flash and RAM before and after the change.

## 5. When it goes wrong

- Feed the watchdog in one place, and only when every task has reported progress since the last time. Fed from a timer
  interrupt it guards nothing. Its limit is longer than the longest erase; waits for the network are cut into pieces.
- At start, keep the reason for the reset, then clear it. A device that resets each hour must be able to tell.
- Set an output's level before its direction. After a reset, a panic or a lost sensor each output goes to its safe
  state: motors and heaters off; for a fan, a brake or a valve look it up or ask. A panic in the field ends in a reset,
  not in an endless loop.

## 6. Sleep, settings, updates

- Test the wake-up condition with interrupts off and sleep before one can run (how: `references/chips.md`), or the event
  slips in between and the device sleeps on.
- Power can go at any byte. Keep settings in two copies with counter and checksum, or use the maker's storage library.
  Write only what changed, and work out the years: writes a day against the cycles in the data sheet.
- An update never overwrites the image that runs. It is checked, tried once, and confirmed by the new image after its
  self-test. If not, the next reset brings the old one back.
- eFuses and one-time memory cannot be undone, nor can the highest read protection of many chips. A wrong AVR fuse locks
  out the usual programmer. Write such steps only if the task asks for that, and never run them.

## 7. Prove it without a board

- Put decisions and arithmetic into files without hardware headers; time and pin values come in as arguments. Test them
  on the host with `-fsanitize=address,undefined`. A sketch of a few lines does not need this split.
- Build each board your change reaches, with `-Wall -Wextra`, and read the new warnings. Dozens of boards? One of each
  chip family, and name them.
- The project's compiler is not here (IAR, Keil, XC8)? Do not move the project to another one. Test the changed logic on
  the host and write "not built".
- Start the image in an emulator, always under `timeout`: firmware that hangs never ends by itself.
- The report has three lists: run on the host, run in an emulator (which machine), not tried. Pins, analog values, exact
  timing, current and radio are in the third, each with the step to do on the board.

## More

- `references/emulators.md`: before running firmware. Which emulator for which chip, commands, exit codes, blind spots.
- `references/updates.md`: updates over the air, bootloaders, settings in flash. With a power-cut test.
- `references/chips.md`: traps of Arduino and AVR, ESP32, Cortex-M, RP2040 and RP2350, FreeRTOS.
- `references/board-files.md`: linker scripts, start-up code, Rust without `std`, device trees and overlays.
