# Darude on Android

## Install a single grain

Open a web grain in Darude. Choose **Grain actions → Install on device**.
In the new tab, tap **Install app** or use Chrome's **Add to Home screen**
menu. Confirm the browser prompt. The exact choices, including whether
Android offers a web app or a shortcut, depend on the browser and device.

Each web grain has a separate HTTPS origin, manifest, launch URL and icon.
Two Jot lists can have separate home-screen entries. Launches go directly
to the grain and use your browser session. Sign in again if needed.
Installing adds no permissions. Offline behavior still depends on each
grain's own service worker. The platform leaves app HTML and workers alone.

## Keep a named shelf on the home screen

Darude Shelves is an optional companion app for Android 8.0 and later.
It works with a Darude server over HTTPS and a launcher that supports
widgets. It requires no Google account or Play Services.

1. Install the APK. For a test build, download and extract the
   **darude-shelves-debug** artifact from the **Darude Shelves** GitHub
   Actions run for the revision you're testing. See signing notes below.
2. On the server with the matching platform changes, open **Manage shelf →
   Android home screen**. Give this device a recognizable name and select
   **Pair device**.
3. Tap **Open Darude Shelves** on the phone. Alternatively, choose **Copy
   pairing link** and paste it into Darude Shelves. Confirm the server
   address before connecting. Keep this one-use link private. It expires in
   five minutes.
4. Tap **Add to home screen** and confirm placement. If needed, long-press
   the home screen, select **Widgets → Darude Shelves** and pick the
   connected shelf.

The small widget opens a folder. Resize it to see a grid with direct
grain links. Tap the title for the whole shelf. Long-press a grain in the
folder to pin an individual shortcut on supported launchers. Android
controls placement and confirmation. Apps can't manage the contents
of an arbitrary launcher folder.

Opening the folder or tapping **Refresh** requests the current order,
labels, icons and links. Android also schedules a background sync roughly
every 30 minutes, subject to network access and battery management. While
offline, the widget keeps its last successful copy. Removing a widget
leaves its connection available to other widgets on that phone.

## What pairing grants

A device gets read access to launcher metadata on **one named shelf**,
including future additions. Opening any grain still requires browser
authorization. The companion has no browser cookie, grain data access,
ability to edit the shelf, or right to list other shelves.

The signed-in browser creates a pairing code under
`/api/shelves/:id/widgets`. The link carries the code in its fragment.
The app exchanges it at `POST /api/widget/pair` for an opaque key.
The exchange and subsequent `GET /api/widget` and `DELETE /api/widget`
requests send bearer credentials over HTTPS and disallow redirects.
The server stores only token digests. The phone stores its key and
cached metadata in private app storage with Android backup disabled.

Use **Disconnect** on the shelf's Android panel to revoke a device,
including a lost phone. The server checks the original grant and current
item rights when serving the feed. Revoked devices lose sync immediately.
The next successful contact clears stale metadata and disables pinned
shortcuts. A disconnected device can still display previously saved
labels and icons until it reconnects. If you disconnect locally while
offline, also revoke the device in the shell.

## Build and test

Use JDK 21, the Android command-line tools, and zip. Set `JAVA_HOME`
and `ANDROID_HOME`, then run from the repository root.

```sh
sdkmanager 'platforms;android-35' 'build-tools;35.0.0'
android/test.sh
android/build.sh
adb install -r android/build/darude-shelves.apk
```

The script verifies the APK and signs with a local test key in
`~/.android/darude-shelves-debug.jks`. CI uses a fresh test key per run.
Android requires a matching key for in-place updates. Disconnect and
uninstall first if switching test keys. For repeatable distribution, set
`DARUDE_KEYSTORE` and `DARUDE_KEY_PASSWORD` to your own single-key
keystore path and password. Keep the key private.

The shell browser suite covers the pairing UI. The platform HTTP tests
exercise the manifest and credential lifecycle. The packaged Chromium
test in `scripts/e2e-android-shelves.py` uses the Relay test harness,
a Jot package and a local platformd binary.
