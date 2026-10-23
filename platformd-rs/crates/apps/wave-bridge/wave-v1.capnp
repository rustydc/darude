@0xd1a2b3c4d5e6f7a8;
# wave.v1 — query and mutate Apache Wave through a bridge that runs
# alongside the Wave JVM inside the wave grain. The bridge speaks
# capnp-rpc on /darude/run/cap.sock and HTTP on 127.0.0.1:9898 over
# the grain's loopback.
#
# Identity model: every call carries a participant id, but the cap
# itself has it pre-bound at session-handshake time. The bridge
# attaches the participant as X-Darude-Username when calling Wave;
# Wave's DarudeAuthFilter (in apps/wave/bridge-java) auto-creates the
# account and sets the session principal, so the call is attributed
# to that user in Wave's audit trail. The platform's powerbox-offer
# flow dials the bridge's session.sock with (Principal, rights); the
# bridge returns a wave.v1 cap whose participant is the principal's
# username.
#
# Rights model: the grant's rights are frozen into the cap at the
# same handshake. `read` covers the query and notification surface
# (search, getWave, getBlip, subscribe, listen, watch); every
# mutating method requires the `mutate` right (`owner` implies it)
# and fails with a clear error on a read-only cap.

using TextWriter = import "/text-writer.capnp".TextWriter;
using ChangeListener = import "/change-listener.capnp".ChangeListener;
using ChangeSubscription = import "/change-listener.capnp".Subscription;

interface WaveV1 {
  search     @0 (req :SearchRequest)     -> (resp :SearchResponse);
  getWave    @1 (req :GetWaveRequest)    -> (resp :GetWaveResponse);
  getBlip    @2 (req :GetBlipRequest)    -> (resp :GetBlipResponse);
  # Requires the `mutate` right.
  createWave @3 (req :CreateWaveRequest) -> (resp :CreateWaveResponse);
  # Requires the `mutate` right.
  appendBlip @4 (req :AppendBlipRequest) -> (resp :AppendBlipResponse);

  # Subscribe to live wave-change notifications: the bridge calls
  # `subscriber.event(...)` once per delta committed to a matching
  # wavelet. Drop the returned Subscription to tear the stream down.
  #
  # The returned Subscription cap's lifetime IS the subscription's
  # lifetime — drop it (or have the broker sever it) and the bridge
  # tears the stream down.
  #
  # Implementation: the bridge holds one long-lived HTTP GET against
  # Wave's /_darude/wave/events SSE stream. DarudeWaveServlet
  # registers as a WaveBus.Subscriber inside the JVM and fans deltas
  # into per-connection queues. Events arrive in commit order per
  # wavelet; no ordering guarantee across wavelets.
  subscribe  @5 (req :SubscribeRequest, subscriber :Subscriber) -> (subscription :Subscription);

  # Subscribe to lightweight text-only change notifications — each
  # event a human-readable description the LLM can consume directly.
  #
  # Same wire mechanism as subscribe() (the bridge taps the SSE
  # stream once per wave). listen() is the cap-agnostic shape
  # (rustpad.v1.listen returns the same Subscription type), so an
  # agent can hold one ChangeListener and route both wave + pad
  # events through it. Live only: the stream dies when either grain
  # hibernates. To be notified with a Trigger (e.g. one from
  # notifyMe), use watch() instead.
  listen @7 (listener :ChangeListener) -> (subscription :ChangeSubscription);

  # Open a streaming writer onto an existing blip: each append()
  # commits a delta at the end of the blip. Requires the `mutate`
  # right; dropping the returned cap closes the writer.
  #
  # Holding the returned cap holds the writer; every append() commits
  # a small delta against the blip's current document version. Same
  # OT rules as any other client edit — concurrent user typing
  # transforms against the writer's ops correctly.
  #
  # The Java side handles each append as a document.modify operation
  # with ModifyHow.INSERT_AFTER, no range/index, which defaults to
  # "after the entire document" = end-of-blip. So appends accumulate
  # in order at the tail of whatever's currently in the blip.
  #
  # Bridge-side: appends through one writer cap are serialised
  # (tokio Mutex with FIFO ordering) so chunks land in send order
  # even though WaveletProvider would happily OT them out-of-order.
  # Across multiple writer caps on the same blip there's no
  # cross-writer ordering — the bridge submits in whatever interleave
  # the runtime picks.
  # The returned cap implements TextWriter (shared with
  # rustpad.v1.openWriter). Holding the cap holds the writer; drop
  # it (or sever via broker) and the bridge stops accepting
  # appends. There is no explicit close — the cap going away IS
  # the close.
  #
  # Requires the `mutate` right — the returned TextWriter is a
  # write surface, so a read-only cap can't open one.
  openBlipWriter @6 (req :OpenBlipWriterRequest) -> (writer :TextWriter);

  # --- Rich text ----------------------------------------------------
  #
  # Wave's rich text is plain text plus annotation ranges (the same
  # model the GWT editor uses): styling is expressed as key/value
  # annotations over [start, end) character ranges of the blip's
  # text, e.g. style/fontWeight=bold, style/fontStyle=italic,
  # style/textDecoration=underline, style/color=#ff0000,
  # link/manual=https://example.com. Offsets are in the same text
  # coordinates as GetBlipResponse.text (the first character of a
  # blip is the implicit leading newline of its first line, so
  # visible text usually starts at offset 1).
  #
  # View: getBlip returns the annotation list alongside the text.
  # Edit: annotate/clearAnnotation set or remove one annotation over
  # a range; appendMarkup appends pre-styled content in one call.

  # Set annotation `key` to `value` over [start, end) of the blip's
  # text — styling (style/*) or hyperlinks (link/manual). Requires
  # the `mutate` right.
  #
  # Styling keys the Wave client renders live under style/* (see
  # above); link/manual makes the range a hyperlink. Runs as a
  # document.modify ANNOTATE op — concurrent user edits OT against
  # it like any other client edit.
  annotate @8 (req :AnnotateRequest) -> ();

  # Remove annotation `key` from [start, end) of the blip's text.
  # Requires the `mutate` right.
  clearAnnotation @9 (req :ClearAnnotationRequest) -> ();

  # Append markup (an XML fragment) to the end of a blip as a new
  # line. Only conversation-schema vocabulary is accepted — use
  # annotate() for styling. Requires the `mutate` right.
  #
  # Wave-in-a-Box only accepts vocabulary that is valid in its
  # conversation document schema (e.g. <line/> for line breaks);
  # arbitrary HTML styling tags like <b> are NOT supported. Invalid
  # markup fails the call without modifying the blip.
  appendMarkup @10 (req :AppendMarkupRequest) -> ();

  # === Durable change notifications (docs/durable-held-caps.md) ===
  #
  # subscribe()/listen() above are live streams — they die when either
  # grain hibernates. watch() survives that: `notifyMe` is a
  # persistable Trigger the CALLER owns (it implements restorable.v1
  # so the platform can rebuild it on wake). The bridge `save()`s it
  # once — getting a durable token + the caller's wakeup policy — and
  # fires it with a nextCursor (lastModified, unix millis) on each
  # coalesced change, waking the caller per that policy. The
  # notification says only "something changed up to N"; the Sink
  # drains the specifics by re-reading through search()/getWave().
  # Returns a `Watch` to stop. NOTE: the bridge probes Wave only while
  # this grain is awake, so a change made while BOTH grains sleep is
  # detected on this grain's next wake — pair a watch with a
  # schedule.v1 wake (or UI traffic) for freshness.
  watch @11 (req :WatchRequest) -> (watch :Watch);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this schema
    # needn't import trigger.v1; the bridge casts it).
    notifyMe @0 :Capability;
    # Scope: one wave id to watch, or empty = the participant's whole
    # inbox/search view.
    #
    # Change signal for one wave = the max blip lastModified from
    # getWave's view; for the inbox view = the max digest lastModified
    # the search page reports. The bridge probes AS the cap's bound
    # participant, so a watch sees exactly what the cap holder could
    # read.
    waveId @1 :Text;
  }

  # One annotation over a range of the blip's text. Half-open range
  # [start, end) in the same coordinates as GetBlipResponse.text.
  struct Annotation {
    key   @0 :Text;
    value @1 :Text;
    start @2 :UInt32;
    end   @3 :UInt32;
  }

  struct AnnotateRequest {
    waveId @0 :Text;
    blipId @1 :Text;
    start  @2 :UInt32;
    end    @3 :UInt32;
    key    @4 :Text;
    value  @5 :Text;
  }

  struct ClearAnnotationRequest {
    waveId @0 :Text;
    blipId @1 :Text;
    start  @2 :UInt32;
    end    @3 :UInt32;
    key    @4 :Text;
  }

  struct AppendMarkupRequest {
    waveId @0 :Text;
    blipId @1 :Text;
    markup @2 :Text;
  }

  struct OpenBlipWriterRequest {
    waveId @0 :Text;
    # The blip to append into. Must already exist (use createWave
    # or appendBlip to get one). The bridge does not implicitly
    # create blips on first append.
    blipId @1 :Text;
  }

  interface Subscriber {
    # Called for each wave change matching the subscription filter.
    #
    # The bridge does NOT retry on call failure — if the caller's
    # cap is severed or unreachable, the next event causes the
    # bridge to drop the subscription (mirroring the cap going
    # away on the caller's side).
    event @0 (event :ChangeEvent) -> ();
  }

  # A handle with no methods. Holding it keeps the subscription
  # alive; dropping it (the capnp release reaches the bridge, or
  # the broker severs a caretaker in its chain) tears it down.
  interface Subscription {}

  struct SubscribeRequest {
    # Optional filter. Empty list = every wavelet the bridge sees.
    # Each entry is a wave id (e.g. "local.net!w+abc"); wavelet
    # filtering inside a wave isn't exposed — events fire for any
    # wavelet whose wave id matches.
    waveIds @0 :List(Text);
  }

  struct ChangeEvent {
    waveId    @0 :Text;
    waveletId @1 :Text;
    # Participant who authored the delta. Wave's delta-level field;
    # in a multi-op delta every op shares this author.
    author    @2 :Text;
    # Application timestamp (epoch ms) from the delta.
    timestamp @3 :UInt64;
    # Resulting wavelet version after the delta applied.
    version   @4 :UInt64;
    # Cheap categorisation so consumers can filter without parsing
    # operations. Anything we can't classify cleanly becomes
    # `other`; consumers wanting structural detail can call
    # getWave().
    kind      @5 :EventKind;
    # Best-effort blip id this event targets. Empty if the delta
    # touched multiple blips or affected wavelet-level state.
    blipId    @6 :Text;
  }

  enum EventKind {
    other              @0;
    blipAdded          @1;
    blipModified       @2;
    participantAdded   @3;
    participantRemoved @4;
  }

  struct SearchRequest {
    # Wave's search syntax — same string a user types in the search
    # box. "in:inbox", "with:alice@local.net", etc. Empty == inbox.
    query  @0 :Text;
    offset @1 :UInt32;
    # 0 = bridge default (10).
    limit  @2 :UInt32;
  }

  struct SearchResponse {
    digests @0 :List(Digest);
    total   @1 :UInt32;
  }

  struct Digest {
    waveId       @0 :Text;
    title        @1 :Text;
    snippet      @2 :Text;
    participants @3 :List(Text);
    # Last-modified time in epoch ms. 0 if Wave didn't report.
    lastModified @4 :UInt64;
    blipCount    @5 :UInt32;
  }

  struct GetWaveRequest {
    waveId @0 :Text;
  }

  struct GetWaveResponse {
    title        @0 :Text;
    participants @1 :List(Text);
    blips        @2 :List(BlipRef);
  }

  struct BlipRef {
    blipId   @0 :Text;
    author   @1 :Text;
    # Empty for the conversation's root blip.
    parentId @2 :Text;
  }

  struct GetBlipRequest {
    waveId @0 :Text;
    blipId @1 :Text;
  }

  struct GetBlipResponse {
    text         @0 :Text;
    author       @1 :Text;
    lastModified @2 :UInt64;
    # Rich-text styling/link annotations over `text` (see the
    # rich-text section above for the key vocabulary).
    annotations  @3 :List(Annotation);
  }

  struct CreateWaveRequest {
    initialBlipText @0 :Text;
    # Additional participants beyond the caller, who is added
    # automatically as the wave's creator.
    participants    @1 :List(Text);
  }

  struct CreateWaveResponse {
    waveId     @0 :Text;
    rootBlipId @1 :Text;
  }

  struct AppendBlipRequest {
    waveId       @0 :Text;
    # Empty == append as a new top-level reply to the root.
    parentBlipId @1 :Text;
    text         @2 :Text;
  }

  struct AppendBlipResponse {
    blipId @0 :Text;
  }
}
