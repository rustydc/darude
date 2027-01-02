# Skylight Bridge

An unofficial bridge from a single Skylight household to Darude. The owner
can pair one Skylight shopping or to-do list with one Jot checklist. Other
grains and agents can request specific [Skylight tools](skylight-v1.capnp).
Only the Jot checklist has automatic sync.

## Connecting a household

1. Launch **Skylight Bridge** from the app library. Allow network access to
   `app.ourskylight.com`. Photo uploads also need the S3 hosts in the manifest.
2. Select **Connect Skylight**, then **Open Skylight**. Complete the password
   and verification steps on Skylight's site. Copy the entire final
   `https://ourskylight.com/welcome?…` address into the bridge within ten
   minutes. This URL contains a one-time authorization code. Keep it out of
   chat, screenshots and logs. If the redirect drops the code or state, stop
   and start sign-in again.
3. Pick a frame. For shopping, select an existing list on that frame.
   These choices stay fixed for the lifetime of the grain so grants cannot
   silently switch to a different frame or list. Use a new grain for another
   household or list.
4. For Jot sync, open **Access → Connect grains**. Choose this bridge as
   the receiver and Jot as the service, grant `jot.v1` with `edit` and use
   the `jot` slot. In the bridge, refresh the choices, pick the authorized
   checklist and select **Preview sync**. Check the counts and confirm
   **Start two-way sync**. If either list changes, preview again.

Use a small test list first. Check the members of both lists before you
pair them. Anyone who can read one list can see synced items from the
other. Anyone with edit rights on either list can change the other through
sync. The Jot edit capability grants access to that entire checklist.
The bridge copies only item text and checked state.

## What sync does

- The first pass includes checked items. It matches unique names, requests
  review on mismatches and copies unmatched items in both directions.
  Rename ambiguous duplicates to distinguish them. Jot sections, hierarchy,
  attribution, notes and ordering stay local. Items arriving in Jot start
  ungrouped. If a checkbox would also change other rows, resolve it in Jot.
- Each pair stores both item IDs and the last common text and checkmark.
  The bridge compares each field separately. Renaming milk in Jot and
  checking it on the frame combines both changes. Two different renames
  wait for the owner to pick a version. If one side removes an item,
  explicitly restore it or delete the remaining copy. If both remove it,
  forget the pair. Each decision is tied to the observed versions.
- The bridge checks again before updates and verifies the resulting rows.
  The services have no shared transaction. A simultaneous change during a
  remote write can still race. The bridge records an add before sending
  it. After a lost response, inspect both lists and confirm the match or
  retry from a fresh snapshot. It never blindly replays the add.
- The worker runs shortly after startup and waits two minutes between
  passes. Each pass starts at most 20 operations and stops starting more
  after 12 seconds. A large initial import can take several passes.
  **Sync now** runs one pass even while paused. Closing the tab leaves the
  grain running. Stopping the grain stops polling until it starts again.
- The worker checks the original grant on every pass. Losing that grant
  stops sync. To change grants, **Unpair** and preview the new pairing.
  Unpairing drops the mapping and keeps both lists intact. **Disconnect**
  removes local account tokens and pauses sync, retaining the mapping and
  fixed frame and list. Reconnecting requires access to the original frame.
  Disconnecting does not revoke upstream sessions or Darude grants.

## Delegating tools

Grant only the required rights on `skylight.v1`. All actions on Skylight use
the connected household account. Select only `lists` for a read-only
shopping assistant. For example, a CapsScript grain connected under the
label `sky` can call `await sky.listItems()`.

| Right | Available operations |
| --- | --- |
| `lists` | Read the selected list |
| `edit-lists` | Read, add, rename, check and reopen items |
| `calendar` | Read events by date range and time zone |
| `add-events` | Add an all-day or timed event |
| `chores` | Read family member IDs, assignments and occurrences |
| `edit-chores` | Create one-time chores and complete chores |
| `meals` | Read meals, recipe records and meal slots |
| `plan-meals` | Schedule a recipe |
| `send-photos` | Send a JPEG or PNG up to 8 MiB with an optional caption |

Account setup and sync controls are owner-only. Skylight's mobile OAuth
flow requests the broad `everything` scope. PKCE and state are checked in
the grain. Account tokens, the device identifier and sync data are kept in
`bridge.json` in private grain state, written atomically with mode 0600.
Protect grain backups as credentials. The bridge does not provide separate
at-rest encryption. Media uploads use a separate HTTPS request to an
allowlisted S3 destination without the account bearer token.

This integration follows the [community wire documentation](https://github.com/skylight-community/skylight-openapi)
and the [Go client's presigned upload flow](https://github.com/sebrandon1/go-skylight).
Skylight can change the hosted login, API and upload endpoints. Availability
depends on the account, device and subscription. The tests below use
fixtures and a local Darude server. Live account and hardware verification
are still needed.

## Verification

From `platformd-rs`, run the Rust suite, including the local Skylight simulator.

```sh
cargo test --locked -p darude-skylight-bridge
cargo clippy --locked -p darude-skylight-bridge --all-targets -- -D warnings
python3 crates/apps/skylight-bridge/tests/ui.py
```

The UI test needs Python Playwright and Chromium. For the packaging test,
build platformd, the static egress bridge and the first-party images (including
Jot and CapsScript), then run the following command from `platformd-rs`.

```sh
RUST_LOG=info python3 crates/apps/skylight-bridge/tests/packaged.py
```

Set `SKYLIGHT_PACKAGE` to a standalone tar.gz to exercise package upload
on a platformd build that predates the catalog entry.
