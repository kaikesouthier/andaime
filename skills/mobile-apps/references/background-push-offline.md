# Background work, push, offline changes

State: December 2026.

## What the system grants

| Means | What you get |
|---|---|
| Android WorkManager, periodic | at most every 15 minutes, later while the phone sleeps |
| Android exact alarm | not granted to fresh installs (target 33 and up, from Android 14). Ask `canScheduleExactAlarms()` first. Only for alarms, timers, calendars |
| Android foreground service | a type in the manifest and its permission (target 34). Starting it from the background throws (target 31), with few exceptions. `dataSync` and `mediaProcessing`: 6 hours in 24, then `onTimeout` must call `stopSelf` within seconds, or the app crashes (target 35) |
| iOS, leaving the app | 5 seconds in the background callback. `beginBackgroundTask` asks for a little more: call it before the work begins, not in that callback, and end it always, or the system ends the app |
| iOS `BGAppRefreshTask` | up to 30 seconds, at a time the system picks |
| iOS transfer of files | a background `URLSession` goes on while the app sleeps |
| iOS silent push | no promise of delivery; not more than two or three an hour; 30 seconds; header `apns-push-type: background`, priority 5 |

- Never promise "every five minutes" on a screen or in a text. What must happen at a fixed time happens on the server, and the app catches up when it is opened.
- Do not ask to be left out of battery saving. Google Play allows that only when the core function breaks without it.
- Alarms are gone after a restart of the phone: set them again at `BOOT_COMPLETED`. iOS keeps at most 64 planned local notifications and drops the others without a word: plan the next ones and fill up at each start.
- On iOS a Keychain item cannot be read while the phone is locked, unless it was stored with `kSecAttrAccessibleAfterFirstUnlock`. A background job that needs the token needs that. "Not readable now" is not "signed out".
- Prove a background job by running it. Android: `adb shell dumpsys jobscheduler` shows its number and which condition is still open. Start it with `adb shell cmd jobscheduler run -f ID NUMBER`; for WorkManager on Android 14 and up put `-n androidx.work.systemjobscheduler` before `ID`. WorkManager still skips a periodic or retried job whose time has not come: test that with `setPeriodDelayMet` of `TestDriver` (`work-testing`). iOS: only from the debugger on a real device; without one, test the body and report the start as not tried.

## Push

- Ask for the address (token or installation id) at every start and send it to the server with the account and a time. One person has several devices. FCM moves from registration tokens to installation ids in 2026 and both work: stay with what the project has.
- Signing out must remove it on the server, or the next person on that phone gets the messages of the last one.
- Server: delete the address at `410 Unregistered` from Apple or `404 UNREGISTERED` from FCM. `400 BadDeviceToken` often means that a token of a debug build went to the production host, or the reverse. A payload holds at most 4 KB.
- Android shows nothing until the person allows it (Android 13 and up) and a channel exists (8 and up). Ask when the use is clear, not at the first start.
- FCM on Android: with a `notification` part and the app in the background, the system shows it, `onMessageReceived` is not called, and your data arrives only with the tap, in the extras of the intent. Test the tap with the app closed.
- High priority only for what the person sees at once. Silent updates go with normal priority.
- iOS shows nothing while the app is open unless `willPresent` returns how.
- The text is readable on a locked screen: "New message", not its content, where that is private.
- A push only says that something is new. The app fetches the truth from the server, because pushes get lost and arrive twice.
- The FCM v2 types (`RemoteNotification`, `BackgroundSync`) stand in Google's guides but are a preview in December 2026. Do not take them up unless the task says so.

## Changes made offline

Only build this if the task wants work without a connection. A plain "try again" that keeps what was typed is enough for many forms.

1. In one database transaction write the change and an entry in a queue: id, action, content, key, version it is based on, tries, last error.
2. Show it at once, with a sign that it is not sent.
3. One sender works through the queue, in order for each record. It starts on opening, on a new connection and from a background job.
4. The server stores the key with the result and answers a repeat with that same result.

- No answer or a 5xx: stop, wait longer each time. A 401: renew the sign-in once, then stop and ask the person; the queue stays. Other 4xx except 408 and 429: do not repeat, show the entry with a way to change or drop it. One bad entry must not block all others for ever.
- Two devices changed the same record: the server compares the version and answers 409. Decide for each field and write it down: last one wins is fine for a setting, not for a long text. Amounts and counts are sent as "plus 2", not as the new total.
- A deleted record needs a mark on the server, or a device that was offline brings it back.
- The phone's clock can be wrong. Order by what the server assigned.
- Signing out with unsent entries: say so and ask. Entries of one account must never be sent under another.

Test it like this:
- Airplane mode on, create two, change one, end the app, open it, airplane mode off: the server has exactly two, with the change.
- The server saves but its answer is lost (a stand-in that saves and then closes the connection): after the repeat there is one row.
- Start the new version on a database file of the old one with an unsent entry: the entry is still there and is sent.

## Sources

developer.android.com/develop/background-work (alarms, services/fgs, define-work, testing), the sources of WorkManager and of the Android job scheduler, developer.android.com/training/monitoring-device-state/doze-standby, firebase.google.com/docs/cloud-messaging, developer.apple.com/documentation/usernotifications, developer.apple.com/documentation/backgroundtasks and /security/restricting-keychain-item-accessibility.
