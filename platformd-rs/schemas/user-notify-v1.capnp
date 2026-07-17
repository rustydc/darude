@0xd8b3f61c29a47e05;
# UserNotify — the "attention" platform capability: let a grain ping
# its OWNER's devices (Web Push today) with a short, human-readable
# message. The counterpart to powerbox-request.capnp on the altitude
# ladder: powerbox asks for authority over the owner's RESOURCES
# (consent-mediated); notify asks only for the owner's ATTENTION, so it
# is manifest-declared and launch-granted like the other platform caps
# (spawn, schedule, shelf, powerbox_request) — see
# rpc::is_platform_synth and install::grant_user_notify_caps.
#
# Consent layers, in order of authority:
#   1. Device level: nothing reaches a phone unless the owner enabled
#      notifications there (the shell PWA's subscribe flow). No
#      subscriptions ⇒ notify() succeeds with delivered = 0.
#   2. Per-grain sever: the grant is its own parentless row — cutting
#      it in the capabilities tab mutes exactly this grain.
#   3. A per-row rate limit platform-side, so a looping agent can't
#      buzz a phone unbounded. The limit keys on the AUTHORITY ROW, so
#      a script the grain forwards the cap into (code-exec tools=[...])
#      draws from the same budget.
#
# For an LLM agent the cap lowers into an ordinary `notify` tool via
# the standard schema introspection — "tell me when the build is done"
# needs no new agent machinery.

interface UserNotifyV1 {
  # Ping the grain owner's subscribed devices. `title`/`body` are shown
  # verbatim on the notification; keep them short (the platform clips
  # defensively). `tag` is the coalescing key — notifications with the
  # same tag REPLACE each other on the device rather than stacking, so
  # a progress-updating agent should reuse one tag. Empty tag = a
  # per-grain default (still coalesced per grain, not unbounded).
  #
  # Returns how many device subscriptions accepted the delivery. 0 is
  # success — the owner simply has no subscribed device — so callers
  # should NOT retry on 0. Errors: severed cap, rate limit exceeded,
  # or a grain with no resolvable owner (platform-owned grains).
  notify @0 (title :Text, body :Text, tag :Text) -> (delivered :UInt32);

  # Retract: close the notification carrying `tag` on ALL of the
  # owner's devices — the cross-device acknowledgement ("read it on
  # the phone, the tablet goes quiet"). Delivered as a silent push the
  # service worker turns into close-by-tag; browsers budget silent
  # pushes, so call this on real acknowledgement (the owner actually
  # viewed the thing), not speculatively. Empty tag = the same
  # per-grain default tag notify() uses. Draws from the same rate
  # budget and honors the same sever/owner gates as notify().
  dismiss @1 (tag :Text) -> ();
}
