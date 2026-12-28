# Flutter, React Native, Expo

State: December 2026 (Flutter 3.50; React Native 0.89; Expo SDK 58, which holds React Native 0.88). Read the project's own version first: `pubspec.lock` and `flutter --version`, or `package.json`. Do not raise it unless the task says so.

## Flutter

- Release build without network: the template puts the `INTERNET` permission only into the debug and profile manifests. It belongs into `android/app/src/main/AndroidManifest.xml`. See it: `apkanalyzer manifest permissions build/app/outputs/flutter-apk/app-release.apk`.
- Material and Cupertino moved into the packages `material_ui` and `cupertino_ui`; `package:flutter/material.dart` is deprecated from 3.50. Use the import that the project uses and do not mix both. Moving all of it is a task of its own (`dart fix --apply --code=migrate_design_widgets`).
- After an upgrade to 3.50 an old `android/` folder no longer builds: it needs Android Gradle Plugin 9.1.1 and Gradle 9.3.1 or later, and neither `flutter upgrade` nor the build changes them. Plugin version 10 is refused.
- Xcode 27: the app must use scenes, or it ends at launch. From 3.41 the tool changes an untouched `AppDelegate` itself. A changed one is moved by hand: plugin registration goes into `didInitializeImplicitFlutterEngine`, and `Info.plist` gets a scene manifest with `FlutterSceneDelegate`.
- Restoring after the system ended the app does nothing without `restorationScopeId` on the app widget. Lists and text fields then need a `restorationId`, own values a `RestorableProperty`, and routes `restorablePush`. A field with a controller of its own does not get its text back by that: use `RestorableTextEditingController`. Keep it under 50 KB: all saved state shares 1 MB, and beyond that Android crashes.
- Leaving with typed text: `PopScope(canPop: false, onPopInvokedWithResult: ...)`. `WillPopScope` is deprecated and does not work with the back animation.
- A failed `build` is red in debug and only a grey area in release. A grey area in a picture is a crash, not a design.

Widget tests take the place of many looks at an emulator. A row or column that overflows makes the test fail by itself:

```dart
testWidgets('form fits a small phone, large text, keyboard open', (tester) async {
  tester.view.physicalSize = const Size(1080, 1920);
  tester.view.devicePixelRatio = 3; // 360 x 640
  tester.platformDispatcher.textScaleFactorTestValue = 2;
  addTearDown(tester.view.reset);
  addTearDown(tester.platformDispatcher.clearAllTestValues);
  await tester.pumpWidget(const MaterialApp(home: SignInPage()));
  final field = find.byType(TextField).last;
  await tester.ensureVisible(field);
  await tester.pumpAndSettle();
  await tester.tap(field);
  tester.view.viewInsets = const FakeViewPadding(bottom: 900); // the keyboard opens, 300 high
  await tester.pumpAndSettle();
  const keyboardTop = 340; // 640 - 300
  expect(tester.getRect(field).bottom, lessThanOrEqualTo(keyboardTop));
  await tester.ensureVisible(find.text('Sign in')); // scrolls, if the page can
  await tester.pumpAndSettle();
  expect(tester.getRect(find.text('Sign in')).bottom, lessThanOrEqualTo(keyboardTop));
});
```

The test draws no keyboard, so `hitTestable()` also finds a button that the keyboard would cover. Compare the positions.

In pictures from tests the text is made of squares until a font is loaded with `FontLoader`. That is no fault of the page. Such pictures also differ between operating systems: compare them only on the system that made them.

## React Native and Expo

- Who owns `ios/` and `android/`? If they are missing or in `.gitignore`, they are generated: change `app.json` or a config plugin, because edits there are lost at the next `npx expo prebuild --clean`. If they are committed, edit them and do not run prebuild, which would overwrite them.
- Add packages with `npx expo install NAME`, not `npm install`: it picks the version that fits the SDK. Afterwards `CI=1 npx expo install --check` and `npx expo-doctor` report nothing.
- A package with native code needs a new app build. An update over the air that uses it crashes older builds. Check `runtimeVersion`: the policy `fingerprint` changes by itself with the native part, `appVersion` only when somebody raises the number.
- `KeyboardAvoidingView` needs `behavior="padding"` on Android too. The widespread `Platform.OS === 'ios' ? 'padding' : undefined` leaves the field under the keyboard, because the window no longer shrinks when the app draws edge to edge. Under a navigation header pass its height as `keyboardVerticalOffset`. Do not combine it with keyboard mode `pan`.
- `SafeAreaView` from `react-native` is deprecated. Take `react-native-safe-area-context`.
- `Dimensions.get()` at the top of a file is wrong after the first resize. Use `useWindowDimensions()`.
- While a `Modal` is open, `BackHandler` gets nothing. Back works only through its `onRequestClose`.
- Links need both: `Linking.getInitialURL()` for a closed app and the `url` event for an open one.
- `allowFontScaling={false}` hides a layout fault. For a tab label or a badge that cannot grow, `maxFontSizeMultiplier` is enough.
- State that is saved as a whole into AsyncStorage takes tokens and personal data with it, unencrypted. Leave those parts out of what is saved.
- Expo Go on Android gets no push from a server (since SDK 53). It needs a development build.
- Xcode 27: from 0.88 React Native can start from a scene delegate. An older project moves the start out of `AppDelegate`, passes links on to `RCTLinkingManager` and gets a scene manifest. Expo SDK 58 generates this in prebuild.
- New projects from 0.89 take their iOS packages from the Swift Package Manager; a `Podfile` may still lie there, but `pod install` stops with an error. `run-ios` and `build-ios` add new native packages by themselves. Projects with CocoaPods stay as they are.
- React Native 0.89 sets the Android target to 37: read `target-and-store.md` before that upgrade.

## Sources

docs.flutter.dev/release/breaking-changes, docs.flutter.dev/deployment/android, docs.flutter.dev/platform-integration/android/restore-state-android, api.flutter.dev/flutter/flutter_test, reactnative.dev/docs and the posts on 0.88 and 0.89, docs.expo.dev (continuous native generation, runtime versions, keyboard handling), expo.dev/changelog/sdk-58.
