# Updates and settings that survive a power cut

## The update, step by step

1. Write the new image into the slot that does not run. The running image and the bootloader stay untouched.
2. Before you mark it: size, target board, version, and signature over the whole image. A checksum shows damage, not who
   made it. A wrong or cut image ends here, and the device keeps running.
3. Mark it for one trial start, then reset.
4. The new image tests itself. The test covers what the next update needs: network, update server, storage. "It reached
   main" is not enough: an image without network then stays for ever and can no longer be updated.
5. It confirms itself. If the test does not finish within a set time, it resets, and the bootloader takes the old one.

No room for two slots? Then a small loader that is never overwritten must be able to receive an image again, and the
report says that a failed update leaves the device waiting for one.

What is often forgotten:

- Settings: after going back, the old image reads what the new one wrote. Convert them only after confirming, or write
  the new form under a new key and leave the old one.
- Devices in the field have the old bootloader and the old partition table. The new image must fit their slot, and a new
  bootloader option does nothing there. Test the update with the bootloader binary that was shipped.
- The watchdog runs during download, erase and trial, and each step is shorter than its limit.
- Many devices: a few get the update first, the rest when these have reported the new version. Each retry waits a random
  time, or after an outage all devices come back in the same second.
- Each device has its own key and password. One for all is lost with the first device that somebody opens.
- Keep the ELF file of each released image. Without it an address from a crash report says nothing.

## Traps of the common ones

| System | Trap |
|---|---|
| ESP-IDF up to 6.1 | Going back is off by default: `CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y`. |
| ESP-IDF from 6.2 (beta in 2026-12) | On by default, but the image is confirmed before `app_main` runs. For your own self-test set `CONFIG_BOOTLOADER_APP_ROLLBACK_CONFIRM_BY_APP=y`. |
| ESP-IDF, all | Confirm: `esp_ota_mark_app_valid_cancel_rollback()`. Failed: `esp_ota_mark_app_invalid_rollback_and_reboot()`. Two `ota` slots and `otadata` (0x2000) are needed; app slots start at multiples of 0x10000. Power lost in the first run also counts as failed, so keep the self-test short. |
| Arduino core for ESP32 | Going back is on, but the image is confirmed before `setup()` runs. For your own self-test define `extern "C" bool verifyRollbackLater() { return true; }` (without `extern "C"` it is ignored in silence) and confirm with the call above. |
| MCUboot | Overwrite mode cannot go back; use a swap mode. `boot_request_upgrade(BOOT_UPGRADE_TEST)`, then `boot_write_img_confirmed()`. An image signed with `imgtool --confirm` skips the trial. |
| MCUboot | The default signing keys are public. A product needs its own, and the private one stays out of the repository. |
| embassy-boot | Confirm with `mark_booted()`. The DFU slot is at least one page larger than the active one. Use `verify_and_mark_updated` for signed images. |

## Settings in flash

- Erase works by sector and on most chips sets all bits to 1; writing only turns 1 into 0. (STM32L0x1 erases to 0.)
  Flash with error correction (STM32 G4 and others) takes each write unit only once after an erase, a second time only
  with all zeros. Take sector size, write size and cycles from the data sheet. Example: ATmega328P has 10,000 cycles for
  flash and 100,000 for EEPROM.
- Sum: one write a minute is 525,600 a year. Spread it over many places, write on change, or write less often.
- Write the new copy into the other slot, never over the only good one. The checksum also covers the counter. Compare
  counters as `(int32_t)(b - a) > 0`.
- Both copies bad: start with safe defaults and report it. Do not hang.
- Low voltage damages writes. Keep the brown-out reset on.
- ESP32: use NVS (keys up to 15 characters, call `nvs_commit`). It is made for settings, not for a growing log.

## Test: cut the power at every byte

On the host, with a flash made of an array. This finds what no test on a desk finds:

```c
static uint8_t mem[2 * SECTOR];
static long budget;                 /* bytes until the power fails; -1: never */
static jmp_buf cut;
static void step(void) { if (budget-- == 0) longjmp(cut, 1); }
void flash_erase(uint32_t at) { for (uint32_t i = 0; i < SECTOR; i++) { step(); mem[at + i] = 0xFF; } }
void flash_write(uint32_t at, const void *p, uint32_t n) {
    for (uint32_t i = 0; i < n; i++) { step(); mem[at + i] &= ((const uint8_t *)p)[i]; }
}

static long n; static int done;     /* static: they must survive longjmp */
for (n = 0; !done; n++) {
    budget = -1; memset(mem, 0xFF, sizeof mem);
    save(&third); save(&first);     /* both slots are used: the next save must erase an old one */
    budget = n;
    if (!setjmp(cut)) { save(&second); done = 1; }
    budget = -1;
    assert(load(&got) == 0 && (same(&got, &first) || same(&got, &second)));
    save(&third); assert(load(&got) == 0 && same(&got, &third));   /* and it can still save */
}
```

Prove the test: with a store that erases its only copy it must fail. Real flash can also be left half erased, so that is
still open for the board. The same loop works for the update: cut at each write, then "start", and one good image must
be found.

Also test: image cut short, wrong board, wrong signature, older version, image that crashes at once, image that starts
but has no network. In each case the old image runs again.

Sources (2026-12): docs.espressif.com (esp-idf, system/ota and storage/nvs_flash), docs.mcuboot.com/design.html,
embassy.dev/book (bootloader), github.com/espressif/arduino-esp32 (esp32-hal-misc.c), ST RM0440, data sheet ATmega328P.
