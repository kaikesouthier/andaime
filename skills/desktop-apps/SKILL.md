---
name: desktop-apps
description: Programs with a window in Electron, Tauri, WPF, WinUI or Qt. For changes to windows, menus, files, system access, updates, signing, installers.
metadata:
  for: "tauri.conf.json **/src-tauri/** electron-builder.* **/electron/** *.xaml *.qml"
---

# Desktop apps

The usual fault: it works with `dev` and fails once installed. Judge the built one.

## The page may not do everything the system can

For Electron and Tauri. A foreign script in the page can use the whole bridge.

- One function for one task: `saveNote(id, text)`. Never hand over `ipcRenderer`, a free channel name, path or command.
- The system side checks each argument: type, length, and that a path, with links resolved, lies in the allowed folder.
- Leave the safe defaults on: context isolation, sandbox, no Node in the page; in Tauri only the permissions this window
  uses. If a preload or command fails, look up the cause in the reference; never widen the access.
- The page loads its own files only. Other addresses open in the system browser, after a check for `https:` or
  `mailto:`. A window for a foreign site gets no bridge.
- See it: call the new function from the page's console with `../../secret`, a wrong type and an unknown id. All are
  refused.
- All that you ship can be read, also in `app.asar` or a binary: no secret goes in. Sign-in tokens go into the system's
  key store or encrypted with it (`safeStorage`), never plain into `localStorage` or a settings file.

## The installed program lives elsewhere

- Its own folder is read-only. Settings, data and logs go where the system says: `app.getPath('userData')`,
  `appDataDir()`, `QStandardPaths`, `Environment.SpecialFolder`. If that place changes, bring the old files along.
- Started from an icon, the current folder and `PATH` are not those of your shell. Find shipped files from the program's
  own path. Ship helper programs, or name the missing one.
- See it: build, start the result from `/` with a bare environment, use the changed function, look at a picture:
  `xvfb-run -a sh -c 'cd / && env -i HOME="$HOME" DISPLAY="$DISPLAY" XAUTHORITY="$XAUTHORITY" PATH=/usr/bin:/bin /full/path/app'`

## Nobody loses work

- Ways out: close button, quit key, update, shutdown, crash. With unsaved work, ask at the first three, for an update
  before its installer starts; for the rest keep a draft on disk. A program that saves at once needs no question.
- One save after the other, each into a temporary file in the same folder, then renamed over the old one. Two at once
  mix or lose text. For a person's own file keep its access rights, and if it is a link, replace the target.
- If another program changed the open document meanwhile, ask before you write over it.
- Move an unreadable settings file aside and start with defaults; do not write over it.
- A new version reads the files of the old ones. An old one leaves a newer file as it is and says so.
- See it: change something, press the quit key: Cancel keeps everything. Then `kill -9` while typing, and start again.

## Windows, menus, keys

- A second start brings the open window to the front, unless several copies are wanted. Files and links arrive with the
  first start, with a second one, and on macOS as an event that can come before the program is ready. A link comes from
  a stranger: without a question it may open something, not delete, send or run it.
- A program that hides in the tray on close must still end by quit entry, update and shutdown: afterwards
  `pgrep -af '[n]ame'` is empty.
- On macOS the keys for copy, paste and undo come from the Edit menu. Your own menu without those entries breaks them.
- An action exists once; menu, key and button call it and are disabled together. A key for the whole system may be
  taken: check the result and tell the person.
- Restore a window's position only if that screen still exists. Do not mix logical and real pixels.
- See it at 100, 150 and 200 percent and in the smallest window: nothing blurred, cut off or out of reach.
- Long work never runs on the thread that draws. See it: during the longest job the window still moves and Cancel works.

## Versions, updates, removal

- App id, bundle identifier, upgrade code and update key never change after the first release, in Electron nor does
  `productName`: it names the data folder. A new id makes a second program without the data, a new key ends the updates.
- Without a certificate build tools may skip signing and report success. Check the finished file. Never tell people to
  switch a protection off.
- An updater is done when an installed older version has brought itself to the new one with its data, and has refused a
  file with one changed byte.
- Removing takes away program, shortcuts, autostart, link registration and running processes. Documents stay.
- Size and memory, before and after: `du -sh` of the unpacked build, all processes at rest.

## Report

Name the system, the scaling and whether it was the built program. List what you could not run (another system, a real
certificate) as not tried. A branch for one system needs its counterpart for the others.

## More

- `references/electron.md`: for Electron: bridge, links, closing, faults of the package, tests.
- `references/tauri.md`: for Tauri 2: commands, permissions, the three web views, tests.
- `references/release.md`: when you sign, package, update or remove.
- `references/native-ui.md`: for WPF, WinUI, Windows Forms, Qt/QML, or blurred screens.
