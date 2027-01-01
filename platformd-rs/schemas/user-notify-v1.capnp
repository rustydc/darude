@0xd8b3f61c29a47e05;

# Grain notifications go only to users who opted in to this grain, still
# have access, and registered a device. Guest consent ends with the session.
# Declaring user-notify.v1 grants the ability to request delivery. Severing
# the capability mutes the entire grain. Calls share a per-capability budget.
interface UserNotifyV1 {
  # recipient is a Darude user ID (from X-Darude-User-Id), "*" for all
  # subscribers, or empty for the current owner only. The default keeps
  # existing callers private. Never broadcast private replies.
  #
  # Send a short title and body. Tags coalesce within this grain. Empty tag
  # uses the grain default. delivered counts devices accepting delivery.
  # Zero is a success, including for an ineligible recipient. Do not retry.
  notify @0 (title :Text, body :Text, tag :Text, recipient :Text) -> (delivered :UInt32);

  # Close matching notifications on the selected recipient's devices.
  # Use the same recipient and tag as notify. Dismiss only on acknowledgement.
  dismiss @1 (tag :Text, recipient :Text) -> ();

  # Explicit list of Darude user IDs for one event. No wildcard or
  # owner default. Older servers reject the new method, so confidential
  # messages can never be misrouted to a legacy owner-only receiver.
  notifyUsers @2 (title :Text, body :Text, tag :Text, recipients :List(Text)) -> (delivered :UInt32);

  # Ring only explicitly enrolled devices. Supply a fresh canonical UUID
  # per call and explicit user IDs.
  #
  # A phone opens /#call/<callId> on this
  # grain with normal browser authentication. Never use a session secret.
  # Invitations expire after 30 seconds. No delivery or answer oracle.
  incomingCall @3 (callId :Text, caller :Text, recipients :List(Text), requiredRight :Text) -> ();

  # Stop ringing one user (answered elsewhere) or everyone (empty recipient).
  endCall @4 (callId :Text, recipient :Text) -> ();
}
