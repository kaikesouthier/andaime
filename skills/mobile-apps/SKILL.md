---
name: mobile-apps
description: Phone and tablet apps for iOS, Android, Flutter, React Native. For changes to screens, permissions, push, offline use, stored secrets, builds.
metadata:
  for: "*.swift *.kt *.dart AndroidManifest.xml *.xcodeproj/** *.xib *.storyboard"
---

# Mobile apps

## Say what you really ran

- Find out what this machine can do: `emulator -accel-check`, `adb devices`, `xcodebuild -version`. An iOS app, also in Flutter or React Native, is only built on a Mac.
- The report names for each platform: built, run, or only written.
- Build the release variant too. Code shrinking, a missing permission and blocked `http://` often fail only there.
- Android: `./gradlew lintDebug`. A new error `NewApi` means a crash on older phones; neither the build nor a new emulator shows it.
- Shared code often needs a half on each side: permission, purpose text, link filter, push entitlement. Do both, or say which is missing.

## The system ends your app

- An app in the background is ended without warning; typed text and the open screen must come back. A view model outlives a rotation, not this. Put ids and typed text, but no passwords, into saved state (`rememberSaveable`, `SavedStateHandle`, `onSaveInstanceState`, `@SceneStorage`, `RestorationMixin`) and data into the local store when it changes, not in `onDestroy` or `applicationWillTerminate`, which may never run.
- See it on Android: type something, `adb shell input keyevent KEYCODE_HOME`, `adb shell am kill <app id>`, open it from the recent apps. `am force-stop` proves nothing here.
- Location, camera, polling and sockets stop with the screen, unless the task is background work.

## Screen

- The app draws under status bar, navigation bar and camera cutout. Every screen applies these insets once, not twice. Look at the last list item, the button at the bottom and the sign-in screen.
- Open the keyboard in the lowest field on a small phone: the field stays visible, and the button that sends is visible or can be scrolled to.
- Look at each changed screen at 360 x 640 dp, with the largest system text, in landscape and at 840 dp width. No fixed height around text. Switching text scaling off is no repair.
- Lay out by the window's present size, never by device model or a size read once at start. Windows change while the app runs, and newer systems ignore a portrait lock on large screens.
- A button with only an icon needs a spoken name (`contentDescription`, `accessibilityLabel`, `Semantics`) and an area of 48 dp, on iOS 44 pt.
- Android's back closes the keyboard, then the sheet, then the screen, and asks before typed text is lost. `onBackPressed` is no longer called at target 36: use the back dispatcher, `BackHandler` or `PopScope`.

## Permissions

- Ask at the tap that needs it, not at start. Handle five answers: yes, only in part (rough location, some photos), no, no for good, and taken back later in the settings. iOS asks once, Android stops after the second no; then only a way into the settings helps. The rest keeps working.
- Ask no permission for what a system picker gives, such as one photo.
- On iOS each access needs its purpose text in `Info.plist`, or the app crashes.

## Network and data

- A request can hang, or fail after the server has done the work. Give each write a key made once on the device, so a repeat does not count twice; if the server knows no keys, ask it for the result first.
- Several requests get a 401 at once: renew the token once, the others wait. A renewal that fails for lack of network is no sign-out.
- Offline is neither empty nor broken: say so, and keep stored data visible when a refresh fails.
- Old app versions stay in use: a server change must still serve them. The local database migrates from every version shipped. Test with a filled file of an old version. `fallbackToDestructiveMigration` and its like delete the rows.

## Secrets

- Anything in the app package can be read: constants, bundled `.env` values, `--dart-define`, `EXPO_PUBLIC_`. A call that needs a secret goes through your server, or the person enters an own key. Public keys tied to the app id are fine.
- Tokens go into the Keychain, or into storage encrypted with a Keystore key; never into `UserDefaults`, `SharedPreferences` or AsyncStorage. `EncryptedSharedPreferences` is deprecated since 2025: keep it where it works, do not add it.
- Keystore keys do not move to a new phone. Keep the encrypted file out of cloud backup and device transfer (`dataExtractionRules`), and treat a value that cannot be decrypted as signed out, not as a crash.
- Keychain items can survive an uninstall. Clearing them at the first start must not sign out people who only updated.
- Signing out removes tokens, personal data on the device and the push registration on the server. Ask first if changes are unsent.

## Links and push taps

- Try each with the app open, in the background, not running, and signed out: then it goes on to the target after sign-in.
- What arrives comes from strangers: check it, and never pay, delete or change anything without a question.

## More

- `references/run-without-phone.md`: when you build, test or take pictures.
- `references/background-push-offline.md`: when work runs in the background, push is touched, or changes are made offline.
- `references/flutter-react-native.md`: when the project is Flutter, React Native or Expo.
- `references/target-and-store.md`: when the target version, SDK or Xcode is raised, or an upload is prepared.
