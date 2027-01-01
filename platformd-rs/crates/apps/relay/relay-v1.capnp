@0xb2f3294c8e0228bd;

using Blob = import "/blob.capnp".Blob;

interface RelayV1 {
  # List visible conversations. A nonzero peerId means a one-to-one DM.
  # Group DMs and private channels list memberIds. A nonzero
  # privateChannelCreatorId identifies a private channel. Archived channels are read-only.
  conversations @0 () -> (me :Int64, rooms :List(Room));

  # Find a teammate's memberId. An account has the same inbox on the web
  # and through a capability. Service accounts also list an apiHandle.
  members @1 () -> (me :Int64, people :List(Member));

  # Read recent messages and replies in a room, oldest first. Set threadId to
  # a top-level message ID to read just that thread. Use beforeId 0 for latest,
  # then the oldest returned ID for older pages. Limit defaults to 30, max 60.
  history @2 (roomId :Int64, threadId :Int64, beforeId :Int64, limit :UInt32)
      -> (messages :List(Message), more :Bool);

  # Find text or filenames in visible messages, newest first. RoomId 0 searches
  # visible channels and DMs. Use beforeId 0 for the first page and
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

  # Read a visible attachment. Above 8 MiB use offset and limit (up to
  # 4 MiB per range). Repeat at nextOffset until it equals totalBytes.
  # A writable volume can assemble these blobs with writeFile and appendFile.
  attachment @6 (messageId :Int64, offset :UInt32, limit :UInt32)
      -> (file :Blob, totalBytes :UInt32, nextOffset :UInt32);

  # Subscribe a durable Trigger to new messages from others. RoomId 0 covers
  # all visible rooms. Set mentionsOnly for @yourhandle and incoming DMs.
  # relay.message gives roomId, threadId and nextCursor. Read history for text.
  watch @7 (roomId :Int64, mentionsOnly :Bool, notifyMe :Capability) -> (watch :Watch);

  # Open or reuse a group DM with at least two other members. The caller
  # joins automatically. A different set has separate history. Requires edit.
  group @8 (memberIds :List(Int64)) -> (roomId :Int64);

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
    groupDm @5 :Bool;
    privateChannelCreatorId @6 :Int64;
    memberIds @7 :List(Int64);
    archived @8 :Bool;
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
    fileBytes @13 :UInt32;
  }

  # Open one channel or DM as the caller. Writable requires edit.
  openRoom @9 (roomId :Int64, writable :Bool) -> (cap :RoomCap, interfaceId :UInt64, schema :Data);
  # Delegate post-only access to one room or thread (zero for top-level). Requires edit.
  poster @10 (roomId :Int64, threadId :Int64) -> (cap :Poster, interfaceId :UInt64, schema :Data);

  interface RoomCap {
    # Read recent messages. Use beforeId zero for latest, limit at most 60.
    history @0 (beforeId :Int64, limit :UInt32) -> (messages :List(Message), more :Bool);
    # Open one thread by its top-level message ID. Writable requires edit.
    openThread @1 (threadId :Int64, writable :Bool) -> (cap :ThreadCap, interfaceId :UInt64, schema :Data);
    # Read just one message and its attachment.
    openMessage @2 (messageId :Int64) -> (cap :MessageCap, interfaceId :UInt64, schema :Data);
    # Delegate top-level posts only. Requires write access.
    poster @3 () -> (cap :Poster, interfaceId :UInt64, schema :Data);
  }
  interface ThreadCap {
    # Read the root and its replies. Use beforeId zero for latest, limit at most 60.
    history @0 (beforeId :Int64, limit :UInt32) -> (messages :List(Message), more :Bool);
    # Read just one message and its attachment in this thread.
    openMessage @1 (messageId :Int64) -> (cap :MessageCap, interfaceId :UInt64, schema :Data);
    # Delegate replies to this thread only. Requires write access.
    poster @2 () -> (cap :Poster, interfaceId :UInt64, schema :Data);
  }
  interface MessageCap {
    # Read this message only.
    read @0 () -> (message :Message);
    # Read its file. Use ranges up to 4 MiB and continue at nextOffset.
    attachment @1 (offset :UInt32, limit :UInt32) -> (file :Blob, totalBytes :UInt32, nextOffset :UInt32);
  }
  interface Poster {
    # Post to the fixed room or thread. Supply a unique nonce and reuse it only for retries.
    post @0 (text :Text, nonce :Text) -> (messageId :Int64);
  }
}
