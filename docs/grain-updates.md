# Updating a grain

How a grain moves to a new version of its app, and back.

## Apps, releases, grains

- An **app** is an `app_packages` row. Its id is stable: launch grants,
  shelves and spawn scopes name it.
- A **release** is one exact version of an app: an `app_releases` row
  holding the manifest text and the image digest. It never changes. Its
  `digest` hashes both, so new code under an unchanged manifest is a new
  release.
- A **grain** runs one release (`app_instances.release_id`). It launches
  `repo@digest` from that release, so nothing published later can change
  what it runs.

An app's `current_release_id` is what new grains get and what existing
ones are offered.

## Who can publish

There are no publisher signatures. What makes a release an update to *this*
app is that it was published to this app by someone allowed to, not
anything the package says about itself. A package that only claims an app's
id installs as an app of its own.

| App | New releases come from | Its grains update |
|---|---|---|
| ships with Darude (`origin = workspace`) | its directory; noticed at boot and when a grain starts | at their next start |
| uploaded (`origin = upload`) | an admin: `POST /api/apps/:id/releases`, or **Upload new version** in a grain's details | when the owner says so |

An automatic update still waits for the owner if the release needs access
the old one didn't have, or if it has already failed or been undone on that
grain. Publishing never restarts anything.

## What an update does

1. Unpack the new image while the grain is still up.
2. Hold the grain stopped and copy its data to `state.pre-update`.
3. If a person asked for it: **rehearse**. Boot the new release on a second
   copy, with no internet and no connections to other grains. If it doesn't
   come up, the grain goes back to how it was.
4. Switch the release and grant any platform access it newly declares.
5. Start it. If it isn't answering, or doesn't stay up, put back both the
   old release and the old data.

The old release and old data always travel together, since old code may not
be able to read what new code has migrated.

Automatic updates skip step 3: they happen on the way to a start someone is
waiting for, and step 5 still catches a release that won't come up.

"Healthy" means it started, answered HTTP if it serves any, and stayed up a
few seconds. A release that starts but misbehaves is for the owner to
notice; **Undo last update** is there for a week. Undoing also takes the
data back to before the update. What it replaces is kept beside the grain
as `state.pre-rollback`, but nothing in the shell reads it.

Each attempt is a row in `instance_updates`, written before anything is
touched. If the platform dies part-way, the next boot undoes the attempt
before starting any grain.

## New access

`releases::added_access` compares two manifests and lists what the owner
should know: internet access, starting other apps, notifications, extra
sandbox privileges, and so on. The update call has to repeat that list back,
so agreeing to one release never covers another. Slots are not listed: they
stay empty until the owner connects something.

A platform capability the owner revoked is not granted again by an update.

Host-kernel approval belongs to one release
(`docs/isolation-tiers.md`). It follows built-in apps to their next release,
because whoever can change those can change the platform. It does not follow
uploaded apps: they run under gVisor until approved again.

## API

| | |
|---|---|
| `GET /api/instances/:id/release` | version running, version on offer, access it adds, whether the last update can be undone |
| `POST /api/instances/:id/update` | `{releaseId, acceptAccess}`; 409 if either is out of date, or the update failed (with the reason) |
| `POST /api/instances/:id/rollback` | undo the last update |
| `POST /api/apps/:id/releases` | publish a package tar as the app's next release (admin) |

The first three are for whoever manages the grain.

## Publishing from a grain

An agent can build an app and submit it, but only an admin can publish it.

1. In a Workspace, `darude-publish DIR` packs the app and sends it.
   `darude-publish --help` says what `DIR` holds.
2. The submission waits under **Access → Requests**, showing admins which
   grain sent it, its note, the version change and the access it asks for.
3. **Publish** does what an admin's own upload would. For an existing app it
   records a release and changes no running grain: owners are offered the
   update as above. For a new app it adds the app and starts a grain for
   the admin. **Deny** deletes the files.

The Workspace holds `publish.v1`, which can submit and read the status of
its own submissions, nothing else. It can be revoked like any capability,
and spawned children don't get it. An existing Workspace gets it when its
owner accepts the update that adds it.

A submission is untrusted until an admin publishes it (`submissions.rs`):

- It arrives as named files, never an archive the platform unpacks. The
  manifest can only point at files that were sent.
- Every blob in its image must match its digest (`oci_archive.rs`). Images
  are cached by digest, so a false one could replace another app's files.
  Packages an admin uploads get the same check.
- Its manifest `id` picks the uploaded app it updates. Apps that ship with
  Darude can't be updated this way, and an id shared by several uploaded
  apps is refused.
- Size, file count, free disk and the number waiting per grain are limited.

What an admin can't see is what the code does. Publish only what you would
have uploaded yourself.

## Not yet

- Choosing automatic, ask or pinned per grain.
- Removing old releases and their images.

Tests: `scripts/e2e-update-rs.sh`, `scripts/e2e-publish-rs.sh`,
`supervisor/tests.rs`, `releases_tests.rs`, `submissions_tests.rs`.
