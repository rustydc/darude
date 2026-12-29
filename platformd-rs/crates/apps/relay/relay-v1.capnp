@0xb2f3294c8e0228bd;

using Blob = import "/blob.capnp".Blob;

interface RelayV1 {
  # List this workspace's channels and the caller's own direct conversations.
  # Use roomId for history, post or watch. A nonzero peerId identifies a DM.
  conversations @0 () -> (me :Int64, rooms :List(Room));

  # Find a teammate's memberId for a direct conversation. API members have a
  # Darude handle and a separate inbox from browser members.
  members @1 () -> (me :Int64, people :List(Member));

  # Read recent messages and replies in a room, oldest first. Set threadId to
  # a top-level message ID to read just that thread. Use beforeId 0 for latest,
  # then the oldest returned ID for older pages. Limit defaults to 30, max 60.
  history @2 (roomId :Int64, threadId :Int64, beforeId :Int64, limit :UInt32)
      -> (messages :List(Message), more :Bool);

  # Find text or filenames in visible messages, newest first. RoomId 0 searches
  # all channels and only your own DMs. Use beforeId 0 for the first page and
  # the last returned ID for older results. Limit defaults to 30, max 60.
  search @3 (query :Text, roomId :Int64, beforeId :Int64, limit :UInt32)
      -> (messages :List(Message), more :Bool);

  # Open or reuse a private conversation with one other member. Requires edit.
  # Use the returned roomId to read history or post a message.
  direct @4 (memberId :Int64) -> (roomId :Int64);

  # Send a message as the calling principal. Use parentId 0 for a new post or
  # the top-level message ID for a reply. Supply a unique nonce and reuse it
  # only to retry the same send. Requires edit.
  post @5 (roomId :Int64, text :Text, parentId :Int64, nonce :Text) -> (messageId :Int64);

  # Read the file attached to a visible message. Use history or search to find
  # a message with a nonempty fileName.
  attachment @6 (messageId :Int64) -> (file :Blob);

  # Subscribe a durable Trigger to new messages from others. RoomId 0 covers
  # all visible rooms. Set mentionsOnly for @yourhandle and incoming DMs.
  # relay.message gives roomId, threadId and nextCursor. Read history for text.
  watch @7 (roomId :Int64, mentionsOnly :Bool, notifyMe :Capability) -> (watch :Watch);

  interface Watch {
    # Stop this subscription and forget the saved trigger.
    stop @0 ();
  }

  struct Room {
    roomId @0 :Int64;
    name @1 :Text;
    topic @2 :Text;
    peerId @3 :Int64;
    lastMessageId @4 :Int64;
  }

  struct Member {
    memberId @0 :Int64;
    name @1 :Text;
    apiHandle @2 :Text;
  }

  struct Message {
    messageId @0 :Int64;
    roomId @1 :Int64;
    parentId @2 :Int64;
    authorId @3 :Int64;
    author @4 :Text;
    text @5 :Text;
    createdMillis @6 :Int64;
    editedMillis @7 :Int64;
    deleted @8 :Bool;
    pinned @9 :Bool;
    fileName @10 :Text;
    replies @11 :UInt32;
    apiHandle @12 :Text;
  }
}
