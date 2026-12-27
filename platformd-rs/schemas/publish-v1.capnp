@0xd3b7a1c4e95f2806;
# publish.v1 — submit an app package for an admin to publish
# (docs/grain-updates.md).
#
# Platform-served and launch-granted, like powerbox_request.v1, and the
# same shape of authority: holding it lets a grain ASK. A submission
# changes nothing until an admin publishes it from the shell, and even
# then no running grain moves until its owner updates it.
#
# The package arrives as named files rather than an archive, so the
# platform never unpacks one an untrusted grain made.

interface Publisher {
  # Start a submission. `note` tells the admin what changed; `asNew` adds
  # a separate app even if one with this id was uploaded before.
  submit @0 (note :Text, asNew :Bool) -> (upload :Upload);

  # What became of a submission from this grain: `pending`, `published`,
  # `denied` or `replaced` (by a newer submission of the same app).
  status @1 (id :Text) -> (status :Text);

  interface Upload {
    # Append `data` to one of the package's files, named by its path in
    # the app directory. Send chunks in order, a few MiB at most each.
    write @0 (path :Text, data :Data) -> ();

    # Check the package and put it in front of an admin. Returns the
    # submission's id and one line saying what it would change. Dropping
    # the upload without calling this discards it.
    finish @1 () -> (id :Text, summary :Text);
  }
}
