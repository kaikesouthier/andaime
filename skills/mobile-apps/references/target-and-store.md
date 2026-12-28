# Raising the target, preparing an upload

State: December 2026. Dates and limits move each year: read the page named at the end before you rely on one.

## What the stores accept now

| | Rule |
|---|---|
| Google Play, new apps and updates | target 36 since 31 August 2026 (the extension ended on 1 November) |
| Google Play, apps that stay unchanged | target 35, or people with newer phones no longer find them |
| Google Play, native libraries | 16 KB memory pages for target 35 and up; updates without it are blocked from 1 February 2027 |
| App Store | Xcode 26 or later with an SDK 26 since 28 April 2026; lowest system iOS 13 since 9 September 2026 |
| Android outside Play | in Brazil, Indonesia, Singapore and Thailand the developer must be verified since 30 September 2026, for participating stores; worldwide from 2027 |

Raise the target only as its own change, with a look at every screen.

## Android: what changes with the target

- 35: the app draws under the system bars on Android 15. Colours set for the status bar do nothing.
- 36: the way out of that is gone. `onBackPressed` and `KEYCODE_BACK` no longer arrive; in an old app with many screens `android:enableOnBackInvokedCallback="false"` on one activity gives time, but not for ever. From 600 dp smallest width, fixed orientation, `resizeableActivity="false"` and aspect limits are ignored; for a while `android.window.PROPERTY_COMPAT_ALLOW_RESTRICTED_RESIZABILITY` brings them back. Games are left out.
- 37: that property is gone too. Reaching devices in the local network needs the runtime permission `ACCESS_LOCAL_NETWORK`. Codes in ordinary text messages can be read only after three hours: use SMS Retriever or User Consent. Sound from the background needs a foreground service. Changing `static final` fields by reflection fails.
- 16 KB pages need two checks. `zipalign -c -P 16 -v 4 app.apk` looks only at the packing. For each 64-bit `.so`, also those of libraries, `llvm-objdump -p lib.so | grep LOAD` (from the NDK) must show `align 2**14` or more. Then start the app on an emulator image with 16 KB (`adb shell getconf PAGE_SIZE` prints 16384): a message about compatibility mode means not done. Android Gradle Plugin 8.5.1 and NDK r28 or later do it by themselves for your own code, not for finished `.so` files.

## iOS: what changes with the iOS 27 SDK

- An app that has not adopted scenes ends at launch: `UIApplicationSceneManifest` with a configuration in `Info.plist`, or `application(_:configurationForConnecting:options:)`. `applicationDidBecomeActive` and its sisters are then no longer called; their work moves into the scene delegate, also the opening of links.
- Without a launch screen key (`UILaunchScreen` or a storyboard) the upload is refused.
- iPhone windows change their size, also in the middle of use on the folding model. `UIRequiresFullScreen` no longer prevents it. Search for `UIScreen.main`, `UIDevice.current.orientation` and `userInterfaceIdiom` in layout code and replace them by the size of the view and the size class. Left and right insets can differ.
- `UIDesignRequiresCompatibility` is ignored: the app gets the system's present look. Look at every bar and sheet.

## Release build

- `./gradlew bundleRelease` makes the `.aab` for the store. That file cannot be installed: start the APK of the same variant (`assembleRelease`) and walk through sign-in, one request, one stored record and one link. Without the release key, sign a copy for this test only: `apksigner sign --ks ~/.android/debug.keystore --ks-pass pass:android copy.apk`. With code shrinking, classes found by name (JSON models, reflection, native calls) disappear: add the narrowest keep rule, do not switch shrinking off.
- `apkanalyzer manifest target-sdk`, `manifest permissions` and `manifest debuggable` on the APK, `bundletool dump manifest --bundle app.aab` on the bundle: the target you meant, no permission you cannot explain, not debuggable.
- Keys and passwords for signing are never in the repository. If they are missing, say so; do not make new ones: an app signed with another key cannot update the old one.
- App links work in tests and fail from the store when `assetlinks.json` holds the fingerprint of the upload key. With Play App Signing it must hold the one shown in Play Console. No redirect on that file. Check: `adb shell pm get-app-links ID` says `verified`.
- Each upload needs a higher build number. Raise it only if the project does this by hand.
- Keep `mapping.txt` and the dSYM files of the build, or crash reports cannot be read.

## Points that reviews send back

- An app in which people can make an account must let them delete it inside the app. Google also wants a web page for it.
- Digital goods and functions go through the store's own purchase, physical goods do not. The exceptions differ by country and change: ask the owner instead of deciding.
- Sign-in with Google, Facebook or the like as the main way: Apple wants a second one that shares only name and mail address, allows hiding the address, and does not track. Own accounts alone are free of this.
- The review needs an account that works, a server that is up, and a note where new functions are.
- `PrivacyInfo.xcprivacy` gives a reason for each listed API. `UserDefaults` is one of them (`CA92.1` for the app's own values), also file times, free space and time since start. Libraries bring their own file.
- Purpose texts say what the person gets from it, in every language of the app. A library that only contains the call needs one too.
- `READ_MEDIA_IMAGES` and `READ_MEDIA_VIDEO` are for gallery-like apps. Others use the photo picker.
- Each foreground service type needs an explanation and a video in Play Console.
- Personal data sent to others, also to an AI service, needs a clear yes before it is sent.
- The privacy forms in both stores must match what code and libraries send. Give the owner a list: data, purpose, recipient.
- A personal Play account opened after 13 November 2023 needs 12 testers for 14 days in a row before the first release. Say this early.

The upload, the forms, prices and contracts are the owner's. Hand over the file, its checks and the open points.

## Sources

developer.android.com/google/play/requirements/target-sdk, /about/versions/16/behavior-changes-16, /about/versions/17/behavior-changes-17, /guide/practices/page-sizes, /developer-verification, /training/app-links/troubleshoot; developer.apple.com/news/upcoming-requirements, /app-store/review/guidelines, technotes TN3187, TN3192, TN3208; support.google.com/googleplay/android-developer answers 13327111, 14115180, 14151465, 13392821.
