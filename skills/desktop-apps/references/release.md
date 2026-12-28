# Signing, installers, updates, removal

State of December 2026. You seldom have the certificate, the other system or the store account. Then build unsigned, check
what can be checked, and write down the exact command that is still to be run and by whom.

## Is the finished file really signed?

When no certificate is found, electron-builder leaves out the signing, writes a line in the log and ends with success.
`forceCodeSigning: true` in the release configuration turns that into an error. After signing nothing in the program may
be changed.

| System | Check on the finished file |
|---|---|
| Windows | `signtool verify /pa /all /tw setup.exe`, and the installed `.exe` too. `/tw` warns if the time stamp is missing |
| macOS | `codesign -vvv --deep --strict X.app`; `codesign -dvv X.app` shows `Timestamp=`; `spctl -vvv --assess --type exec X.app`; `xcrun stapler validate X.app` |

**Windows.** Sign with `/fd SHA256 /tr <address> /td SHA256`. Without a time stamp the signature ends with the certificate,
and certificates issued since 2026-03-01 last 460 days at most. SmartScreen warns about every new publisher until enough
people have installed it, which can take weeks; an EV certificate no longer changes that. Do not promise "no warning".

**macOS.** Developer ID Application certificate, hardened runtime, secure time stamp, no `get-task-allow`. Then
`xcrun notarytool submit X.zip --keychain-profile <name> --wait` (`altool` is refused since November 2023), read
`xcrun notarytool log <id> --keychain-profile <name>` also after success, and `xcrun stapler staple X.app`. A ZIP cannot
be stapled: staple the program, then pack it again. Without this people must allow the program in the system settings.

**Tools.** The website of electron-builder describes version 27, which is not released; 26 is current and places some
settings elsewhere. Read the types in `node_modules/app-builder-lib/out/`. Certificates and passwords come from the build
environment (`CSC_LINK`, `APPLE_API_KEY`, `TAURI_SIGNING_PRIVATE_KEY`; Tauri does not read that one from `.env`).

## Which machine builds what

- Signed and notarized macOS programs: on macOS. MSI: on Windows. NSIS setups can be made on Linux; for Tauri that way is
  less tested, so the result must run once on Windows.
- Linux: build on the oldest distribution you support, or it ends with `version 'GLIBC_2.xx' not found`. What it needs:
  `objdump -T app | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1`. Look at the libraries beside it too.
- Native modules and helper programs once for each system and processor.

## Installers

- For one person or for all: decide before the first release. Both NSIS defaults (electron-builder, Tauri) install for one
  person without administrator rights. For all means a question for rights at every update.
- MSI compares three numbers, at most `255.255.65535`. A fourth number is ignored, so two builds that differ only there are
  the same version. The upgrade code stays the same for ever. Tauri derives it from the product name: before renaming, print
  it with `npx tauri inspect wix-upgrade-code` and write it into `bundle.windows.wix.upgradeCode`.
- electron-builder derives its id from `appId`. A changed `appId` breaks silent updates.
- An NSIS update runs the uninstaller of the version that is already there. A fault in your uninstall script therefore shows
  one version later, and what it deletes is deleted at each update. Put `${isUpdated}` around it (electron-builder).
- Tauri fetches WebView2 from the net during installation if it is missing. For machines without net:
  `webviewInstallMode` `offlineInstaller`, about 127 MB more.

## Updates

Test the whole way, with two builds and a local server:

1. Install version N, change settings, make data.
2. Offer N+1. The program reports it, does not restart while somebody works, and installs when asked or at the end.
3. Afterwards: new number in the window, data and settings there, one entry in the list of programs, links and autostart work.
4. Change one byte in the update: refused, and N still starts. Cut the download in the middle: the same.
5. No net: the program starts as fast as before and says nothing alarming.

- Tauri: `bundle.createUpdaterArtifacts: true`. `plugins.updater.pubkey` is the text of the key, `signature` in the JSON the
  text of the `.sig` file; a path works in neither. All systems in the JSON must be complete, or the check fails for
  everybody. A server without news answers 204. A released build takes `https` addresses only; for the local
  test use a `--debug` build. On Windows the program ends when
  the installation begins: save before.
- If the Tauri key is lost, no installed copy can be updated again. Ask who keeps it before the first release.
- electron-updater: on macOS the program must be signed and `zip` must be built beside `dmg`. In development it needs
  `dev-app-update.yml` and `autoUpdater.forceDevUpdateConfig = true`. A token in `publish` ends up readable in the installed
  `app-update.yml`.
- A bad version is replaced by a higher number. The same number is not fetched again.
- Electron's own `autoUpdater` does nothing on Linux. In a store, Flatpak or Snap the store updates: switch yours off there.

## Removal

- Before installing: `touch /tmp/stamp`. After removing: `find ~/.config ~/.local ~/.cache -newer /tmp/stamp`. On Windows look
  at the list of programs, the Start menu, autostart, the link scheme and `%APPDATA%`, `%LOCALAPPDATA%`.
- Settings may stay; say so. Documents always stay. electron-builder keeps the data unless `deleteAppDataOnUninstall` is set
  (one-click setup only). Set it only if the task asks.
- An MSIX package cannot write into its own folder, and new files under `AppData` go to a private place that is
  removed with it. Do not keep documents there.

## Linux

- `desktop-file-validate x.desktop`. `Exec=app %U` or links and files never arrive; `MimeType=x-scheme-handler/myapp;` for
  links; `StartupWMClass` equal to the class of the window, or the dock shows a second, plain icon.
- An AppImage with the old runtime, the default in electron-builder 26, needs FUSE 2 (Ubuntu 24.04: package
  `libfuse2t64`). Offer a `.deb` or `.rpm` beside it.
- Electron's sandbox needs user namespaces, which Ubuntu from 24.04 and some other systems restrict for unknown programs.
  The `.deb` of electron-builder brings an AppArmor profile that allows them; an AppImage has none and may not
  start there. Start the package on a fresh system of that kind before you call it finished.
- Do not ship it with the sandbox off. electron-builder 26 does so by itself: it writes `--no-sandbox` into the menu
  entry of an AppImage unless `appImage.executableArgs` is set, `[]` is enough. Search all `.desktop` files for the flag.

Sources: learn.microsoft.com/windows/apps/package-and-deploy/smartscreen-reputation, cabforum.org (ballot CSC-31),
developer.apple.com/documentation/security/customizing-the-notarization-workflow, electron.build/docs/nsis,
v2.tauri.app/plugin/updater, docs.appimage.org.
