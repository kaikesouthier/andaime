# Games on a web page, and shaders

## The loop

```js
const STEP = 1 / 60;
let last, rest = 0;
function frame(now) {
  if (last === undefined) last = now;
  rest += Math.min((now - last) / 1000, 0.25);   // back from another tab: no jump
  last = now;
  while (rest >= STEP) { step(state, takeInput(), STEP); rest -= STEP; }
  draw(state, rest / STEP);                      // place between the last two steps
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
```

- `requestAnimationFrame` runs as often as the screen shows pictures (60, 120, 144) and stops in a hidden tab. Pause on
  `visibilitychange`, and save there: `hidden` is the last event a page can count on.
- Start this loop once for the life of the page. A second start on "again" doubles the speed.

## Input

```js
const held = new Set(), pressed = new Set();
addEventListener("keydown", e => {
  if (e.target.closest?.("input, textarea, select")) return;   // or a name cannot hold a space
  if (["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Space"].includes(e.code)) e.preventDefault();
  if (!e.repeat) pressed.add(e.code);
  held.add(e.code);
});
addEventListener("keyup", e => held.delete(e.code));
addEventListener("blur", () => { held.clear(); pressed.clear(); });
function takeInput() { const p = new Set(pressed); pressed.clear(); return { held, pressed: p }; }
```

- `event.code` is the place on the keyboard, so WASD also works on a French one. For the letter in a help text or a
  typed name use `event.key`.
- Touch: pointer events, and `touch-action: none` on the play field only. Without it the browser scrolls and sends
  `pointercancel`; treat that as letting go. Test two fingers: move and shoot at once.
- Turn page coordinates into game coordinates with `getBoundingClientRect()` at each event, or hits are off as soon as
  the field is scaled.
- Gamepads: call `navigator.getGamepads()` in each frame; the object from the event may stand still. A pad shows up only
  after a button was pressed.

## Sound and picture

- Sound starts only after a click, tap or key. `await ctx.resume()` in the handler of the start button, then check
  `ctx.state === "running"`. A game that needs sound to be won says so before.
- Sharp canvas: width and height in real pixels (CSS size times `devicePixelRatio`), then scale the drawing. Pixel art:
  small canvas, `image-rendering: pixelated`, `imageSmoothingEnabled = false`, whole-number places and scales.
- Load pictures, sounds and fonts before the start, with a count on the screen. A failed file gives a message, not a
  black field.
- 2D canvas: draw a background that never changes once on a second canvas. Paths, shadows and text are dear; copies of
  prepared pictures are cheap.

## Phaser and three.js

- Phaser: the constructor of a scene runs once, `init` and `create` at each `restart()`. So starting values belong in
  `init`. Listeners on `this.events`, `this.registry` and `this.scale` and sounds outlive a restart: take them away on
  `Phaser.Scenes.Events.SHUTDOWN`. `update(time, delta)` comes once per picture; Arcade physics has fixed steps.
- three.js: `scene.remove(mesh)` frees nothing on the graphics card. Call `dispose()` on geometry, material and each
  texture. See it: `renderer.info.memory` is the same after three rounds.

## Saves

`localStorage` holds 5 MB per origin and throws when it is full or forbidden, so wrap reading and writing. Safari
deletes it after seven days of use without a click on the page; private windows delete it at the end. Inside a frame on
another site the store is separate or blocked. Offer an export as text or file if a round takes hours. The player can
edit all of it: never believe it for scores that others see.

## Shaders

A shader fault shows as a black or empty picture, not as an exception. Ask for the messages:

- **WebGL:** after compiling, `COMPILE_STATUS` and `getShaderInfoLog`; after linking, `LINK_STATUS` and
  `getProgramInfoLog`. `#version 300 es` stands on the very first line, also in a template string. A fragment shader
  must name `precision highp float;`.
- **WebGPU:** `createShaderModule` does not throw. Read `await module.getCompilationInfo()` and listen to
  `uncapturederror`. `navigator.gpu` can be missing and `requestAdapter()` can give `null`: fall back or say it.
- **Without a graphics card** (tried with Playwright 1.58, Chromium 145): WebGL runs in software with
  `--enable-unsafe-swiftshader`. The small headless browser has no WebGPU; start the full one:
  `launch(channel="chromium", args=["--enable-unsafe-webgpu", "--use-webgpu-adapter=swiftshader"])`. Good for faults and
  pictures, worthless for speed. For trusted pages only.

Faults that only others see:

- A WGSL `vec3f` takes 12 bytes but starts at a multiple of 16. `struct { a: vec3f, b: vec3f }` puts `b` at byte 16, and
  a `f32` after a `vec3f` slips into the gap at 12. Write the offsets next to the code that fills the buffer.
- `mediump` is often full precision on a desktop and 16 bits on a phone. A clock in seconds then moves in steps of 0.5
  after nine minutes. Pass the time wrapped (`t % period`), and use `highp`.
- Division by zero, `normalize` of a zero vector, `pow` of a negative number, `sqrt` below zero: black or flickering
  dots that blur filters spread over the picture. Guard the input, not the result.
- Going over from WebGL to WebGPU: depth runs from 0 to 1 instead of -1 to 1, and textures and frames start at the top.
- The context can be lost (long absence, full memory). `webglcontextlost` needs `preventDefault()`, or it never comes
  back; on `webglcontextrestored` build all textures, buffers and programs anew. Test it with the extension
  `WEBGL_lose_context`.
- The first use of a new shader stops the picture for a moment. Compile and draw each once behind the loading screen.

Compare a picture before and after at the same seed and the same moment, and look at it at the smallest and the largest
size.

Sources: developer.mozilla.org (requestAnimationFrame, visibilitychange, KeyboardEvent.code, storage quotas, WebGL best
practices), www.w3.org/TR/WGSL, github.com/phaserjs/phaser (skills/scenes), github.com/mrdoob/three.js (manual),
chromium.googlesource.com/chromium/src/+/main/docs/gpu/swiftshader.md
