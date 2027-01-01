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
2. Open Darude Shelves, enter your Darude server address, and tap
   **Sign in to Darude**. The app opens your browser. If you're already
   signed in there, you can use that session.
3. Check the server and account, optionally name your phone, and tap
   **Allow and open Darude Shelves**. Use Chrome on Android for the
   return to the app.
4. Choose any shelf marked **Yours** or **Shared with you**. Tap
   **Add to home screen** and confirm placement. Repeat for as many
   widgets as you want. You can also long-press the home screen, select
   **Widgets → Darude Shelves** and choose the shelf for that widget.

The small widget opens a folder. Resize it to see a grid with direct
grain links. Tap the title for the whole shelf. Long-press a grain in
the folder to pin an individual shortcut on supported launchers. Android
controls placement and confirmation. Apps can't manage the contents
of an arbitrary launcher folder.

Opening the app or a folder, or tapping **Refresh**, requests one
snapshot for all your widgets. Android also schedules a background sync
roughly every 30 minutes, subject to network access and battery management.
The next sync picks up newly created or shared shelves, changes to their
contents, and access removals. A removed shelf's widgets prompt you to
choose a shelf. Other widgets keep working. While offline the widget
keeps its last successful copy.

## What sign-in grants

One signed-in account per app installation. Each phone gets read access
to launcher metadata for all the account's current and future named
shelves, including those shared with it. That includes names, order,
labels, icons and ordinary grain URLs. A phone cannot read grain contents,
edit shelves, or manage shares using this credential. Opening a grain
uses the current browser account, which Darude checks separately.

The app opens `/android` with a random state and a PKCE S256 challenge.
Only the browser handles your password. After approval, the browser
returns a short-lived authorization code to the fixed Android package.
The app verifies the state and exchanges the code and its private verifier
at `POST /api/launcher/token`. Codes work once and expire after five
minutes. The phone sends its new bearer key only to `GET /api/launcher`
and `DELETE /api/launcher` over HTTPS, without following redirects.
The server stores token digests. The phone keeps its key and cached
metadata in private app storage with Android backup disabled.

Use **Sign out** in the app to clear all its shelves, or open **Account
menu → Android devices** in Darude and disconnect a phone remotely.
This revokes one device without affecting any other phone or browser.
Cached labels and icons can remain visible until the phone reconnects.
If you sign out offline, also disconnect the phone in Darude.
Removing a single widget leaves the device signed in.

Anyone who tested the earlier per-shelf build should sign in once after
upgrading. Its old credentials are invalidated.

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

The shell browser suite covers device management. The platform HTTP tests
exercise the manifest and credential lifecycle. The packaged Chromium
test in `scripts/e2e-android-shelves.py` uses the Relay test harness,
a Jot package and a local platformd binary.
