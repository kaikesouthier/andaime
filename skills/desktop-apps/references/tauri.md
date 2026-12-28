# Tauri 2

State of December 2026: 2.13 is stable, 3.0 is in alpha. `npx tauri info` prints the installed versions. Documents:
v2.tauri.app. Examples with `allowlist` or `@tauri-apps/api/tauri` are for version 1.

## One command, in all its places

1. The function with `#[tauri::command]`.
2. Its name in the one `tauri::generate_handler![...]`. A second `invoke_handler` replaces the first without a warning.
3. If `src-tauri/build.rs` lists commands (`AppManifest::new().commands(&["save_note"])`), its name there too, and
   `allow-save-note` (with hyphens) in a capability. Without that list every window may call every command of your own.
   Add the list when a window shows foreign content or one window may do less than another.
4. The call in the page: `invoke('save_note', { noteId, text })`. Rust `note_id` is `noteId` in JavaScript.

```rust
use std::{io::Write, sync::Mutex};
use tauri::Manager;

static SAVING: Mutex<()> = Mutex::new(()); // two saves at once mix their text

#[tauri::command]
async fn save_note(app: tauri::AppHandle, note_id: String, text: String) -> Result<(), String> {
    let good = (1..=64).contains(&note_id.len())
        && note_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !good || text.len() > 1_000_000 { return Err("bad input".into()); }
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("notes");
    let (file, tmp) = (dir.join(format!("{note_id}.md")), dir.join(format!("{note_id}.tmp")));
    let _one = SAVING.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::File::create(&tmp))
        .and_then(|mut f| { f.write_all(text.as_bytes())?; f.sync_all() })
        .and_then(|_| std::fs::rename(&tmp, &file))
        .map_err(|e| e.to_string())
}
```

- Calls of an async command run side by side and may end in another order. The page waits for the answer to one save
  before it sends the next, or an old text wins.
- A command without `async` runs on the main thread and freezes the window. Long computing or blocking calls inside `async`
  go into `tauri::async_runtime::spawn_blocking`.
- The limits of the file plugin do not hold for your own commands. A command that takes a path checks it itself.
- An async command with `State<'_, T>` or `&str` must return a `Result`.
- Large binary data: return `tauri::ipc::Response`. A `Vec<u8>` travels as a JSON list of numbers.

## Permissions

- They stand in `src-tauri/capabilities/*.json` and go by window label, not title. A new window whose label is in no file
  can use no plugin and no window function.
- As soon as `app.security.capabilities` in `tauri.conf.json` lists names, all other files are ignored.
- `core:window:default` only reads. Closing, minimising, dragging, setting the title each need their own entry:
  `core:window:allow-close`, `allow-minimize`, `allow-start-dragging`, `allow-set-title`.
- `onCloseRequested` in the page ends with `destroy()`. Without `core:window:allow-destroy` the window never closes again.
- File plugin: a permission alone opens no path, it also needs a scope. `..` is refused. A file picked in the page with
  the dialog plugin is allowed until the program ends; the plugin `persisted-scope` keeps it longer.

| Message | Meaning |
|---|---|
| `Command x not found` | missing in `generate_handler!`, or the plugin was not registered |
| `x not allowed. Permissions associated with this command: ...` | in no capability: add the narrowest one it names |
| `not allowed on window "b"` | the capability is for another label |
| `forbidden path` | permission is there, scope is missing |

A released build only says `Command x not allowed by ACL`. Look for the cause with
`npx tauri build --debug --no-bundle`; the program is then in `src-tauri/target/debug/`.

## Three browsers, not one

Windows: WebView2, a Chromium that updates itself. macOS: the WebKit of the installed macOS. Linux: the WebKitGTK of the
distribution. A picture from Chrome proves only Windows.

- Look up each newer CSS or JavaScript feature for the Safari version of the oldest macOS you promise.
  `bundle.macOS.minimumSystemVersion` is `10.13` if nobody set it: put in what you support, and set the bundler's target
  to match.
- Dragging inside the page (HTML drag and drop) does not work on Windows until the window has `"dragDropEnabled": false`.
  Then Tauri's own event for dropped files is gone.
- There is no content policy until `app.security.csp` is set. Tauri then adds hashes and nonces while building, and
  `'unsafe-inline'` no longer counts: styles added at run time are missing in the built program only. Look at the built one.
- Changing `useHttpsScheme` in a later version empties localStorage, IndexedDB and cookies on Windows.
- `convertFileSrc` needs `assetProtocol` with a narrow scope. On Linux, audio and video ignore that scope.

## Windows, starts, menu

- `outerSize()` and `outerPosition()` give real pixels, your layout counts in logical ones:
  `size.toLogical(await win.scaleFactor())`.
- Single instance: the plugin is registered first. A second start does nothing visible until your callback calls `show()`,
  `unminimize()` and `set_focus()`. For links switch on its feature `deep-link`.
- Links: on macOS only from the bundled program in `/Applications`. On Windows and Linux `register_all()` for development.
- The window-state plugin restores after creation: create the window with `"visible": false`, or it jumps.
- macOS menu: entries on the top level are ignored, the first submenu becomes the program menu. Your own menu replaces the
  standard one, so add the predefined entries for copy, paste, undo, select all and quit.

## Files and programs that come along

- `bundle.resources`, then find them with `app.path().resolve(name, BaseDirectory::Resource)`. Read-only.
  A source that begins with `../` lands under `_up_/`.
- `bundle.externalBin: ["binaries/tool"]` needs the file `binaries/tool-<triple>` for each target
  (`rustc --print host-tuple`). Arguments are allowed one by one in the capability; `"args": true` allows everything.
- Windows: keep `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` in `main.rs`. Child processes
  from `std::process` flash a black window until they get `.creation_flags(0x08000000)` (`CommandExt`).

## Size

`[profile.release]`: `lto = true`, `codegen-units = 1`, `opt-level = "s"`, `strip = true`.
`"removeUnusedCommands": true` under `build` removes plugin commands that no capability names; it does not see
capabilities added at run time.

## Tests

- Page alone: `mockIPC` from `@tauri-apps/api/mocks`, `clearMocks()` after each test. It proves nothing about Rust or
  permissions.
- Whole program on Linux: `tauri-driver` with the package `webkit2gtk-driver`, under `xvfb-run -a`. On macOS that
  driver does not work; `@wdio/tauri-service` for WebdriverIO brings its own, as a plugin in the program under test.
- Scaling on Linux: `GDK_SCALE=2` (whole numbers only).
