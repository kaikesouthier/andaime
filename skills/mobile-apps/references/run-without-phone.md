# Build and look without a phone

State of the tools: December 2026.

## What this machine can do

| Machine | Android | iOS |
|---|---|---|
| Linux with a usable `/dev/kvm` | build, emulator | nothing is built |
| Linux without it, most containers | build, tests on the JVM, pictures of previews | nothing is built |
| Mac | all | build and simulator; Xcode 27 needs Apple silicon and macOS 26.6 |

`emulator -accel-check` decides. If it finds no acceleration, do not fight with an emulator that needs minutes for each step: work as in the next section and say so in the report. If SDK parts or licences are missing and you may not install or accept them, name them exactly.

## Without an emulator

- Android logic: `./gradlew testDebugUnitTest`; with product flavours the task has their name in it, see `./gradlew tasks --all`. Screens: Robolectric in `src/test` runs Compose and Espresso tests and rebuilds a screen with `scenario.recreate()`. It proves nothing about system bars, the keyboard or a WebView.
- Compose pictures: if `command -v android` finds the Android CLI (2026), `android preview list` and `android preview render` turn `@Preview` functions into PNG files. Give the changed screen previews at 360 and 840 dp and with `fontScale = 2f`. Without that tool use what the project has, such as Roborazzi or Paparazzi.
- A new library can bring permissions along: compare `apkanalyzer manifest permissions app.apk` before and after.
- Flutter and Expo can also build for the web (`flutter build web`, `npx expo export --platform web`) if the project has that target. Open it 360 px wide to judge the layout. It proves nothing about keyboard, insets, permissions, push or native modules.
- iOS from Linux: Swift code without UIKit or SwiftUI can sit in a Swift package and be tested with `swift test` if the toolchain is there. Read property lists with a parser:
  `python3 -c "import plistlib,sys; print(plistlib.load(open(sys.argv[1],'rb')))" Info.plist`
- A new Swift file outside Xcode: search `project.pbxproj` for the folder. If it is a `PBXFileSystemSynchronizedRootGroup` (since Xcode 16), the file is found by itself. Otherwise it must be listed in the project file, or it is never compiled and nobody tells you.

## Android emulator without a window

```
emulator -avd NAME -no-window -no-audio -no-boot-anim -no-snapshot -gpu swiftshader > emulator.log 2>&1 &
timeout 300 sh -c 'adb wait-for-device; until [ "$(adb shell getprop sys.boot_completed | tr -d "\r")" = 1 ]; do sleep 2; done'
```

`swiftshader` replaces `swiftshader_indirect` since emulator 36.4.9; older ones need the old name. Without the redirection your shell may wait for the emulator for ever. End it with `adb emu kill`.

- A server on this machine is `10.0.2.2` for the app, not `localhost`. `http://` is refused by default: allow it for that one address in a network security config under `src/debug`, never in `src/main`.
- Picture: `adb exec-out screencap -p > s.png`. Texts and positions: `adb shell uiautomator dump /sdcard/u.xml`, then `adb pull /sdcard/u.xml`. Crash: `adb logcat -b crash -d`.

| Look at | Set | Back |
|---|---|---|
| Small phone, 360 x 640 dp | `adb shell wm size 1080x1920; adb shell wm density 480` | `wm size reset; wm density reset` |
| Tablet | `adb shell wm size 1280x800; adb shell wm density 160` | same |
| Text at 200 % | `adb shell settings put system font_scale 2.0` | `1.0` |
| Dark | `adb shell cmd uimode night yes` | `no` |
| Landscape | `adb shell wm user-rotation lock 1` | `wm user-rotation free` |
| Ended by the system | `adb shell input keyevent KEYCODE_HOME; adb shell am kill ID` | open from the recent apps |
| Offline | `adb shell cmd connectivity airplane-mode enable` | `disable` |
| Permission taken back (ends the app) | `adb shell pm revoke ID android.permission.CAMERA` | `pm grant ...` |
| First start | `adb shell pm clear ID` | |
| Link | `adb shell am start -a android.intent.action.VIEW -d "https://..." ID` | |
| Deep sleep | `adb shell dumpsys battery unplug; adb shell dumpsys deviceidle force-idle` | `dumpsys deviceidle unforce; dumpsys battery reset` |

`adb shell pidof ID` must print nothing after `am kill`. If it still prints a number, the app was not in the background and the test did not happen.

## iOS simulator on a Mac

Names of devices: `xcrun simctl list devices available`. With Xcode 27 the window is called Device Hub, not Simulator. Tests: `xcodebuild test -scheme APP -destination 'platform=iOS Simulator,name=NAME'`.

| Look at | Command |
|---|---|
| Picture | `xcrun simctl io booted screenshot s.png` |
| Largest text | `xcrun simctl ui booted content_size accessibility-extra-extra-extra-large`, back with `large` |
| Dark | `xcrun simctl ui booted appearance dark` |
| First question again | `xcrun simctl privacy booted reset all ID` |
| Push | `xcrun simctl push booted ID payload.json` |
| Link | `xcrun simctl openurl booted "https://..."` |

Speed and battery use are not proven by any emulator or simulator. A scheduled iOS background task can be started only on a real device.

## Sources

developer.android.com/studio/run/emulator-commandline, /studio/run/emulator-acceleration, /tools/agents/android-cli, /training/testing/local-tests/robolectric; Xcode 11.4, 16 and 27 release notes and "Starting and terminating tasks during development" at developer.apple.com.
