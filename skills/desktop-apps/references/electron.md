# Electron

State of December 2026. Supported are the three newest majors: 43, 44, 45; a new one comes every 8 weeks
(releases.electronjs.org/schedule). Read the installed version first: `npx electron --version`.

## Changes that old examples miss

| From | What changed |
|---|---|
| 32 | `file.path` is gone. In the preload: `webUtils.getPathForFile(file)` |
| 38 | in a Wayland session the program runs on Wayland itself: `setPosition` does nothing, `getPosition` gives `[0, 0]` |
| 42 | the binary is fetched at the first start, not at `npm install` (`npx install-electron` fetches it before); on macOS notifications need a signed program |
| 44 | no `clipboard` in page or preload, and in the main process it works with promises; macOS 13 or later; no 32-bit Windows |
| 45 | the sandboxed preload has no `Buffer`, `events`, `url`, `timers` |
| 46 | `safeStorage` only with `encryptStringAsync` and `decryptStringAsync`, which gives `{ result }`. They exist in 45 and read the old data: use them now |

Each step: github.com/electron/electron/blob/main/docs/breaking-changes.md

## One bridge function, in all its places

Handler, preload, type declaration for the page (if the project has one), call. A name that is missing in one of them
fails only when somebody clicks.

```js
// main.js
const HOME = 'app://bundle'                       // plus the dev server's origin, only if !app.isPackaged
let queue = Promise.resolve()                     // one save after the other, or text is lost
ipcMain.handle('note:save', async (e, id, text) => {
  if (e.senderFrame?.origin !== HOME) throw new Error('not allowed')
  if (typeof id !== 'string' || !/^[a-z0-9-]{1,64}$/.test(id)) throw new Error('bad id')
  if (typeof text !== 'string' || text.length > 1e6) throw new Error('bad text')
  const file = path.join(app.getPath('userData'), 'notes', id + '.md')
  const run = async () => {
    await fs.mkdir(path.dirname(file), { recursive: true })
    await fs.writeFile(file + '.tmp', text, { flush: true })
    await fs.rename(file + '.tmp', file)
  }
  return (queue = queue.then(run, run))
})

// preload.js
contextBridge.exposeInMainWorld('notes', {
  save: (id, text) => ipcRenderer.invoke('note:save', id, text),
  onChange: cb => {
    const f = (_event, id) => cb(id)              // the event object would hand over ipcRenderer
    ipcRenderer.on('note:changed', f)
    return () => ipcRenderer.off('note:changed', f)
  }
})

// window
const win = new BrowserWindow({ show: false, backgroundColor: '#ffffff', minWidth: 480, minHeight: 320,
  webPreferences: { preload: path.join(__dirname, 'preload.js') } })
win.once('ready-to-show', () => win.show())       // no white flash
const outside = url => { if (/^(https|mailto):/.test(url)) shell.openExternal(url) }
win.webContents.setWindowOpenHandler(({ url }) => { outside(url); return { action: 'deny' } })
win.webContents.on('will-navigate', e => { if (!e.url.startsWith(HOME + '/')) { e.preventDefault(); outside(e.url) } })
```

- `new URL('app://bundle/x').origin` is the text `null` in Node. Compare the start of the address, slash included.
- Only the message of an error reaches the page. For failures the page must tell apart, return `{ ok: false, code }`.
- Own scheme instead of `file://`: `protocol.registerSchemesAsPrivileged` once, before `ready`, with `standard: true` and
  `secure: true`; then `protocol.handle`, which refuses paths outside the folder. Leave a working `file://` program as it
  is unless the task asks, and compare with its own origin.
- Every request for camera, microphone or location is granted unless `session.setPermissionRequestHandler` says no.
- `sendSync` and long work in the main process stop every window. Use `invoke`, and `utilityProcess` for heavy work.
- Tokens: `safeStorage`. On Linux without a key store it only looks encrypted: `getSelectedStorageBackend()` says
  `basic_text`. Tell the person, or ask at each start instead of storing.

## Second start, files, links

```js
if (!app.requestSingleInstanceLock()) app.quit()
else {
  app.on('open-url', (e, url) => { e.preventDefault(); take(url) })      // macOS; register before ready
  app.on('open-file', (e, file) => { e.preventDefault(); take(file) })
  app.on('second-instance', (_e, argv) => { showWindow(); take(pick(argv)) })
  app.whenReady().then(() => { createWindow(); take(pick(process.argv)) })
}
```

`take` keeps the value until the page is ready. `pick` looks for your scheme or an existing file: the order of `argv` is not
fixed and Chromium adds switches. On macOS and Linux links work only in the packaged program, with the scheme in
`Info.plist` or the `.desktop` file (`protocols`, `fileAssociations` of electron-builder).

## Closing

- A `beforeunload` that returns a value stops the closing without any question; the window seems dead. Use
  `win.on('close', e => { ... })` with `e.preventDefault()` and `dialog.showMessageBox(win, { ... })`. That also ends a quit that
  had begun: after "Discard" call `win.destroy()` and, if it was a quit, `app.quit()` again.
- Hiding on close needs a flag that `before-quit` sets. An update closes the windows before `before-quit` comes: set the flag
  also in `require('electron').autoUpdater.on('before-quit-for-update')`. electron-updater 6 sends it too. Take the flag
  back when the person answers Cancel.
- Ask about unsaved work before you call `quitAndInstall()`. On Windows and Linux electron-updater starts the installer
  first and closes the windows after it: a Cancel in the `close` handler comes too late.
- Windows shutdown sends no `before-quit`. `win.on('session-end')` is the last moment.
- Menu: build it from roles (`appMenu` on macOS, `editMenu`, `windowMenu`). `viewMenu` and the menu you get
  without setting one hold Reload: one key press and the unsaved page is gone. Leave it out of the released program.

## It works with dev, not in the package

| Sign | Cause and way out |
|---|---|
| preload: `module not found`, bridge undefined | a sandboxed preload can load `electron` only, no own files, packages or `import`. Bundle it to one CommonJS file |
| `NODE_MODULE_VERSION` in the message | module built for Node: `npx @electron/rebuild`, per system and processor. Unit tests in plain Node may then need their own copy |
| `ENOENT` or `ENOTDIR` with `app.asar` | the archive is read-only and no folder for others. Put programs and libraries under `asarUnpack` and use the `app.asar.unpacked` path. No `spawn` from inside, no `cwd` in it |
| file missing | `npx @electron/asar list dist/linux-unpacked/resources/app.asar`, then mend `files` or `extraResources` |
| white window | addresses such as `/assets/x.js` under `file://`. Relative base in the bundler |
| black window flashes on Windows | child process without `windowsHide: true` |

## Tests

```js
const { _electron } = require('playwright')
const app = await _electron.launch({ executablePath: 'dist/linux-unpacked/myapp',   // electron-builder --dir; or args: ['.']
  env: { ...process.env, XDG_CONFIG_HOME: tmp } })                                  // fresh userData on Linux
const page = await app.firstWindow()
await app.evaluate(({ dialog }, f) => { dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [f] }) }, file)
await page.screenshot({ path: 'after.png' })
```

- Without a screen: `xvfb-run -a npx playwright test`. Scaling: `args: ['--force-device-scale-factor=1.5']`.
- `Running as root without --no-sandbox is not supported`: run as an ordinary user. That flag never goes into start
  scripts, `.desktop` files or the released program.
- Memory: sum `memory.workingSetSize` (KB) of `app.getAppMetrics()` in the main process.
- Fuses `runAsNode`, `nodeOptions`, `nodeCliInspect` are on by default; switch off those the released program does not need.
  Playwright cannot start a program whose `nodeCliInspect` is off, so test a build that differs only in that.
  `npx @electron/fuses read --app <program>` shows them.
