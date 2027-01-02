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

## Keep a shelf on the home screen

The Darude app is an optional companion for Android 8.0 and later.
It works with a Darude server over HTTPS and a launcher that supports
widgets. It requires no Google account or Play Services.

1. Install the APK. For a test build, download and extract the
   **darude-shelves-debug** artifact from the **Darude for Android** GitHub
   Actions run for the revision you're testing. See signing notes below.
2. Open Darude, enter your Darude server address, and tap
   **Sign in to Darude**. The app opens your browser. If you're already
   signed in there, you can use that session.
3. Check the server and account, optionally name your phone, and tap
   **Allow and open Darude**. Use Chrome on Android for the
   return to the app.
4. Choose **My grains**, one of your named shelves, or a shared shelf. Tap
   **Add to home screen** and confirm placement. Repeat for as many
   widgets as you want. You can also long-press the home screen, select
   **Widgets → Darude** and choose the shelf for that widget.

**My grains** shows your own and shared shelves as folders, followed by
visible grains that aren't on any of those shelves. It preserves the web
shell's grain order and personal labels. A grain on several shelves appears
inside each one with its shelf label. Removing it from the last shelf
returns it to the top level if you still have access. A pinned grain
shortcut keeps working when you file the grain. Only accessible web
entries count. You can still add any named shelf as its own widget.

This is a personal view. Existing device logins keep their original
scope. Check **Include My grains** under **Account menu → Android devices**
for that phone. It appears on the next automatic sync. New sign-ins
include it by default.

The small widget opens a folder. Resize it to see a grid with direct
grain links. Tap the title for the whole shelf. Long-press a grain in
the folder to pin an individual shortcut on supported launchers. Android
controls placement and confirmation. Apps can't manage the contents
of an arbitrary launcher folder.

Opening the app or a folder syncs all shelves, widgets and pinned shortcuts.
While the screen stays open, the app checks again every 30 seconds.
In the background, Darude requests a sync every 15 minutes when connected.
Android can delay jobs to save battery. Shelf sync works independently of
incoming calls and needs no notification permission.
The next sync picks up newly created or shared shelves, changes to their
contents, and access removals. A removed shelf's widgets prompt you to
choose a shelf. Other widgets keep working. While offline the widget
keeps its last successful copy.

## Receive incoming calls

1. In Darude, tap **Turn on incoming calls** and allow notifications.
2. In the browser, check the grains that may ring this device under
   **Allow incoming calls**. To change them later, tap **Choose grains and
   manage access** or open **Account menu → Android devices** in Darude.
3. An incoming call shows a high-priority Android call notification.
   **Answer** opens the grain in your browser. In Relay, choose your mic
   and camera settings and tap **Join**. **Decline** dismisses the
   invitation on your devices. Other participants can continue their call.

The listener is optional. It runs a foreground service with a visible
**Listening for calls** notification and a **Stop** action. The service
holds a long poll open directly to your server, retries outages with
backoff, and requests a restart after reboot or an app update. No external
push provider is involved. This uses battery. Doze, force-stop, restricted
background activity, network loss, Do Not Disturb and notification channel
settings can delay or silence alerts. Android controls heads-up and lock
screen presentation. The app requests no full-screen, microphone, camera
or phone account permissions. Play distribution would require review of
the special-use foreground service.

Call permissions are separate from Web Push. Stopping the listener pauses
this app. Uncheck the grain in the browser to revoke the phone's permission
to see and dismiss its calls. Disconnecting the phone revokes all its
permissions.

### Grain API

A grain with the [user-notify.v1](../platformd-rs/schemas/user-notify-v1.capnp)
capability can call `incomingCall(callId, caller, recipients, requiredRight)`.
Choose a new random canonical UUID for each live call. Supply a short caller
label, 1–64 explicit Darude user IDs, and the participation right (empty for
ordinary grain access). Check the grain's own conversation membership and
mute settings before sending. Rings have a separate budget of six requests
per minute per capability. No delivery count or recipient response is
returned. Use `endCall(callId, recipient)` when a recipient joins on another
device or `endCall(callId, "")` on hangup. Retractions do not consume the
ring budget. Invitations expire after 30 seconds or a platform restart.

The launcher polls `GET /api/launcher/calls`, passing `?after=none` or the last
event ID to wait for a change. It gets the current caller, grain label and
remaining lifetime. Both notification actions use
`POST /api/launcher/calls/{event}` to claim the event once for that user.
Only Answer opens the returned grain URL. Darude fixes the origin and path
and appends `#call/<callId>`. A call ID is a routing hint, never a credential.
Grains must authenticate the browser and verify that the user is eligible
and the exact call is still running before joining. The platform and launcher
are independent of the signaling and media protocols.

## Hide the browser toolbar for shelf launches

Grains opened from a folder, expanded widget or pinned shortcut can run
as Trusted Web Activities. Choose a compatible default browser such as
Chrome. It uses your existing browser session and checks each grain's
HTTPS origin before hiding its toolbar. The grain's own controls and the
Android system bars stay visible. Login and other origins keep browser
controls. An unsupported browser, failed verification or a session that
takes too long to start falls back to an ordinary browser tab or Custom Tab.

To enable this for a server, an administrator needs to approve the
signing certificate once for all its grain origins.

1. Use **Browser toolbar → Copy fingerprint** in the signed-in Darude app.
   Check it against the SHA-256 fingerprint in the trusted build's
   `certificate.txt`. Use the signing certificate fingerprint, not the
   APK file checksum. Only trust signing keys you control or trust to
   distribute updates.
2. In the Darude shell open **Account menu → Android devices → Trusted
   Android builds**. Paste the fingerprint and tap **Trust signing certificate**.
3. Open a grain from the shelf. To troubleshoot, check that
   `https://<grain-host>/.well-known/assetlinks.json` returns HTTP 200
   without a login or redirect, with package `io.darude.shelves` and
   that fingerprint. A reverse proxy must pass this path to Darude.

The list starts empty. Add a new certificate before changing signing keys
and use **Remove** to withdraw trust. Browsers can cache previous results.
The public file only identifies the approved app builds. Trust changes
neither login requirements nor grain permissions.

## What sign-in grants

One signed-in account per app installation. Each phone gets read access
to launcher metadata for the account's current and future named shelves,
including shared shelves, and optionally **My grains**. That includes names, order,
labels, icons and ordinary grain URLs. A phone cannot read grain contents,
edit shelves, or manage shares using this credential. Opening a grain
uses the current browser account, which Darude checks separately.

The app opens `/android` with a random state and a PKCE S256 challenge.
Only the browser handles your password. After approval, the browser
returns a short-lived authorization code to the fixed Android package.
The app verifies the state and exchanges the code and its private verifier
at `POST /api/launcher/token`. Codes work once and expire after five
minutes. The phone sends its bearer key only to the launcher feed,
call endpoints and sign-out endpoint over HTTPS without following redirects.
Only your browser session can enable new permissions.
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
keystore path and password. Keep the signing key private and backed up.
The build writes the public SHA-256 signing fingerprint next to the APK
in `android/build/certificate.txt`.

For a stable distribution build, generate a key once with a private
password and use the same password for the keystore and key.

```sh
keytool -genkeypair -keystore "$HOME/darude-shelves.p12" -storetype PKCS12 \
  -alias shelves -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=Darude"
export DARUDE_KEYSTORE="$HOME/darude-shelves.p12"
read -rsp "Keystore password " DARUDE_KEY_PASSWORD
export DARUDE_KEY_PASSWORD
android/build.sh
unset DARUDE_KEY_PASSWORD
```

Optionally set the Actions secrets `DARUDE_KEYSTORE_BASE64` (the base64
encoded keystore) and `DARUDE_KEY_PASSWORD` in a trusted repository.
The **Darude for Android** workflow will then also publish a
**darude-shelves-release** artifact for builds of `main`. Pull request
builds only produce disposable debug artifacts. Avoid registering a new
debug certificate on your server for every CI run.

The shell browser suite covers device management. The platform HTTP tests
exercise the manifest and credential lifecycle. The packaged Chromium
test in `scripts/e2e-android-shelves.py` uses the Relay test harness,
the packaged Jot and Relay images and a local platformd binary.
