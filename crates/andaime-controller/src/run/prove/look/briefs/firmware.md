# Firmware watch

We get new firmware images for our routers every few weeks and want each one checked the same way, without a person.

1. Drop an image into a folder and the check starts by itself.
2. It unpacks the image and lists every program with its version.
3. For each version it says which publicly known holes apply, with the source.
4. A claim counts only if it was tried: the hole is shown on the unpacked program in a closed-off place. Otherwise it is
   marked "not confirmed".
5. The next image of the same router is compared with the last one: what is new, what is gone.

The result is one report per image that an engineer can read in five minutes.

Images never leave our machines! Nothing may be sent to the vendor.

TBD: which image formats besides squashfs.
