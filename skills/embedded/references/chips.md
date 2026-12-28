# Traps of the common chips

Read the part of your chip and the two general ones: FreeRTOS, if it is used, and I2C.

## Arduino and AVR

- `int` has 16 bits: `delay(60 * 1000)` overflows, write `60000UL`. Times are `unsigned long`.
- An Uno has 2 KB of RAM, and each text constant takes a part of it. Use `Serial.print(F("text"))`, and `PROGMEM` for
  tables; those are read back with `pgm_read_...`. No `String` that grows in `loop()`.
- `printf` with `%f` prints `?`. Print whole numbers, or link the float version (`-Wl,-u,vfprintf -lprintf_flt`).
- Shared values of 16 bits or more: `ATOMIC_BLOCK(ATOMIC_RESTORESTATE)` from `<util/atomic.h>`.
- Interrupt pins differ from board to board. Always `attachInterrupt(digitalPinToInterrupt(pin), ...)`. In a handler
  `delay()` does not work and `millis()` stands still.
- After a reset by the watchdog it stays on, at about 15 ms (ATmega88 and newer). Without this the board resets for
  ever: early, in section `.init3`, save `MCUSR`, set it to 0, call `wdt_disable()`.
- `Wire` on AVR waits without end when the bus hangs: call `Wire.setWireTimeout(25000, true)`. Its buffer has 32 bytes,
  and what is more gets dropped.
- `while (!Serial);` waits for ever on a board with its own USB that runs without a computer. Give it a limit.
- `EEPROM.update()` instead of `write()`. On ESP32 use `Preferences`; `EEPROM` is out of date there.
- Sleep: `cli()`, test the condition, `sleep_enable(); sei(); sleep_cpu();`. The instruction after `sei()` still runs
  before any interrupt, so no event is lost.
- The main `.ino` must have the name of its folder. Files of the folder are joined, and prototypes are added; code that
  you want to test on the host belongs into `.h` and `.cpp`.
- Build: `arduino-cli compile --fqbn arduino:avr:uno --warnings all <folder>`, or `pio run`.

## ESP32

- Stack sizes in ESP-IDF are bytes, not words as in plain FreeRTOS. The same is true for `uxTaskGetStackHighWaterMark`.
- The tick is 10 ms by default (1 ms in the Arduino core). At 10 ms `pdMS_TO_TICKS(5)` is 0, so `vTaskDelay` does not
  wait and the task watchdog fires.
- While flash is written, code and constants in flash cannot be read. A handler that must run then is registered with
  `ESP_INTR_FLAG_IRAM`, and all it calls and reads lies in internal RAM (`IRAM_ATTR`, `DRAM_ATTR`). All other handlers
  wait during that time.
- Two cores: `taskENTER_CRITICAL(&lock)` with a `portMUX_TYPE`. Interrupts off, or the scheduler suspended, does not
  keep out the other core.
- Buffers for DMA: static with `DMA_ATTR`, or `heap_caps_malloc(n, MALLOC_CAP_DMA)`.
- Pins of the first ESP32: 6 to 11 belong to the flash, 34 to 39 are inputs without pull-ups, ADC2 does not work
  together with Wi-Fi. Some pins decide at reset how the chip starts. Other models have other pins: open the page of the
  exact one.
- Read `esp_reset_reason()` at start. `ESP_RST_BROWNOUT` means the supply is too weak. Say so, and do not switch the
  brown-out detector off.
- `setInsecure()` accepts every server, so anybody on the way can read the data or send an update. Give the root
  certificate: `setCACert()` in the Arduino core, `.crt_bundle_attach = esp_crt_bundle_attach` in ESP-IDF.
- Wi-Fi name and password stand in a header that git ignores, with an example file beside it.

## Cortex-M

- The clock of a peripheral must be on before you touch its registers. Otherwise writes are lost or a fault comes.
- Files made by STM32CubeMX: write only between `USER CODE BEGIN` and `USER CODE END`. The next generation removes the
  rest. Pins and clocks are changed in the `.ioc` too, or the next generation brings the old ones back.
- To set one pin use the set/reset register (`BSRR`), not `ODR |= bit`.
- M0 and M0+ fault on 16 or 32-bit access to an address that is not aligned. Copy fields of a packet with `memcpy`; do
  not cast the buffer to a struct.
- M0 and M0+ have no atomic read-modify-write.
- A handler that ends right after it cleared its flag can run twice. Clear first; if it must be last, read the register
  back.
- `HAL_Delay()` in a handler hangs if SysTick does not have the higher priority.
- An FPU with single precision computes `double` in software. Write `1.5f`, and build with `-Wdouble-promotion`.
- M7 with data cache: DMA does not see the cache. Buffers aligned to 32 bytes and a multiple of 32 long; clean before
  sending (`SCB_CleanDCache_by_Addr`), invalidate before reading what came in.
- Sleep: with `PRIMASK` set, `WFI` still wakes and the handler runs after you clear it. So: `__disable_irq()`, test,
  `__WFI()`, `__enable_irq()`. A critical section of FreeRTOS on M3 and up uses `BASEPRI`, which also blocks the waking.
- Fault: save PC and LR, on M3 and up also CFSR and HFSR, then reset. `arm-none-eabi-addr2line -e fw.elf <PC>` names the
  line.

## RP2040 and RP2350

- Code runs from the external flash. While erasing or writing, nothing may read it: use `flash_safe_execute()`, and call
  `flash_safe_execute_core_init()` on the other core first. Erase 4096 bytes, write 256, both aligned.
- Longest watchdog time: 8.3 s on RP2040, 16.7 s on RP2350. A larger value is cut without a message.
- RP2350 of step A2: the internal pull-down does not hold an input low (erratum E9). It takes 8.2 kOhm or less outside,
  or the pull-up with the logic turned round. Repaired from step A3 on.

## FreeRTOS

- In a handler only calls that end in `FromISR`, with `portYIELD_FROM_ISR(woken)` at the end.
- Cortex-M: a small number is a high priority, and 0, the highest, is the default. A handler that calls FreeRTOS needs a
  number equal to or above `configMAX_SYSCALL_INTERRUPT_PRIORITY`. That value is already shifted to the upper bits,
  while `NVIC_SetPriority` takes it unshifted. Keep `configASSERT` on in test builds: it finds this at once.
- Test builds have `configCHECK_FOR_STACK_OVERFLOW 2`.
- A task never returns. It loops or calls `vTaskDelete(NULL)`.

## I2C

- Data sheets print either 7 bits (`0x76`) or 8 bits with the read/write bit (`0xEC`, `0xED`). Arduino, ESP-IDF and
  device trees take 7 bits. STM32 HAL takes the 7-bit value shifted left: `0x76 << 1`.
- Read the identity register of the part first and compare it with the data sheet. A wrong value is an error with its
  own message, not a measurement.

Sources (2026-12): nongnu.org/avr-libc, docs.arduino.cc, docs.espressif.com (esp-idf), RP2350 data sheet appendix D,
github.com/raspberrypi/pico-sdk, freertos.org, ST PM0214 and UM1718, NXP UM10204 section 3.1.16.
