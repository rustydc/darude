// Copyright 2026 Darude contributors. Licensed under Apache 2.0.
package com.darude.wave;

import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import com.google.gson.JsonPrimitive;
import com.google.inject.Inject;
import com.google.inject.Singleton;
import com.google.inject.name.Named;
import com.google.wave.api.Annotation;
import com.google.wave.api.ApiIdSerializer;
import com.google.wave.api.Blip;
import com.google.wave.api.BlipData;
import com.google.wave.api.Range;
import com.google.wave.api.JsonRpcConstant.ParamsProperty;
import com.google.wave.api.JsonRpcResponse;
import com.google.wave.api.OperationQueue;
import com.google.wave.api.OperationRequest;
import com.google.wave.api.OperationType;
import com.google.wave.api.OperationRequest.Parameter;
import com.google.wave.api.ProtocolVersion;
import com.google.wave.api.Wavelet;
import com.google.wave.api.data.converter.EventDataConverterManager;
import com.google.wave.api.impl.DocumentModifyAction;
import com.google.wave.api.impl.DocumentModifyAction.ModifyHow;
import com.google.wave.api.impl.WaveletData;

import org.waveprotocol.box.common.DeltaSequence;
import org.waveprotocol.box.server.CoreSettingsNames;
import org.waveprotocol.box.server.robots.OperationContextImpl;
import org.waveprotocol.box.server.robots.OperationServiceRegistry;
import org.waveprotocol.box.server.robots.util.ConversationUtil;
import org.waveprotocol.box.server.robots.util.LoggingRequestListener;
import org.waveprotocol.box.server.robots.util.OperationUtil;
import org.waveprotocol.box.server.waveserver.WaveBus;
import org.waveprotocol.box.server.waveserver.WaveletProvider;
import org.waveprotocol.wave.model.id.IdConstants;
import org.waveprotocol.wave.model.id.ModernIdSerialiser;
import org.waveprotocol.wave.model.id.WaveletId;
import org.waveprotocol.wave.model.id.WaveletName;
import org.waveprotocol.wave.model.operation.wave.AddParticipant;
import org.waveprotocol.wave.model.operation.wave.RemoveParticipant;
import org.waveprotocol.wave.model.operation.wave.TransformedWaveletDelta;
import org.waveprotocol.wave.model.operation.wave.WaveletBlipOperation;
import org.waveprotocol.wave.model.operation.wave.WaveletOperation;
import org.waveprotocol.wave.model.version.HashedVersion;
import org.waveprotocol.wave.model.wave.ParticipantId;
import org.waveprotocol.wave.model.wave.data.ReadableWaveletData;
import org.waveprotocol.wave.util.logging.Log;

import javax.servlet.http.HttpServlet;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import javax.servlet.http.HttpSession;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.PrintWriter;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Internal mutation surface for the wave.v1 capnp bridge.
 *
 * Mounted at {@code /_darude/wave/*} and registered from
 * {@link DarudeServerMain}'s Guice TypeListener (same machinery that
 * adds {@link DarudeAuthFilter}). The darude reverse proxy refuses
 * any external request whose path starts with {@code /_darude/}, so
 * the only callers are inside the grain netns — in practice the
 * {@code wave-bridge} sibling process. Wave's session-cookie auth
 * (set by DarudeAuthFilter from X-Darude-Username) names the author
 * for the resulting deltas, so the operations log against the real
 * participant.
 *
 * The wire shape is intentionally narrower than the OAuth-secured
 * Data API: each endpoint takes a small flat JSON object and returns
 * a small flat JSON object. The bridge's Rust code never has to know
 * about WaveletData, BlipData, ParamsProperty, or operation queues.
 *
 *   POST /_darude/wave/createWave
 *     in:  {"initialBlipText":"hello","participants":["alice@local.net"]}
 *     out: {"waveId":"local.net!w+...","rootBlipId":"b+..."}
 *
 *   POST /_darude/wave/appendBlip
 *     in:  {"waveId":"...","parentBlipId":"" or "b+...","text":"reply"}
 *     out: {"blipId":"b+..."}
 *
 *   POST /_darude/wave/fetchWave
 *     in:  {"waveId":"..."}
 *     out: wavelet view + per-blip text and rich-text annotations
 *          (see handleFetchWave)
 *
 *   POST /_darude/wave/annotate  (and /clearAnnotation, sans value)
 *     in:  {"waveId":"...","blipId":"...","start":1,"end":5,
 *           "key":"style/fontWeight","value":"bold"}
 *     out: {}
 *
 *   POST /_darude/wave/appendMarkup
 *     in:  {"waveId":"...","blipId":"...","markup":"<line/>more"}
 *     out: {}
 *
 * Defense-in-depth: even with the proxy block, every request goes
 * through {@link #ensureLoopback} which 403s anything that didn't
 * arrive on 127.0.0.1 / ::1. Wave only listens on the loopback
 * connector so this should always succeed for legitimate callers.
 */
@Singleton
@SuppressWarnings("serial")
public final class DarudeWaveServlet extends HttpServlet implements WaveBus.Subscriber {

  private static final Log LOG = Log.get(DarudeWaveServlet.class);
  private static final String CONTENT_TYPE_JSON = "application/json";
  private static final String CONTENT_TYPE_SSE = "text/event-stream";
  private static final WaveletProvider.SubmitRequestListener LOGGING_LISTENER =
      new LoggingRequestListener(LOG);
  private static final String USER_FIELD = "user";

  // Per-SSE-connection queue size. Wave's delta committer pushes into
  // every matching connection's queue; if a queue fills up the
  // connection is closed (so the bridge can reconnect rather than
  // blocking the committer). 256 is enough for bursty edits, small
  // enough that a stuck consumer is bounded.
  private static final int SSE_QUEUE_CAPACITY = 256;

  // SSE heartbeat. We send a `:keepalive` comment line at most this
  // often so a stuck-but-not-broken connection gets noticed.
  private static final long SSE_HEARTBEAT_MS = 15_000;

  private final WaveletProvider waveletProvider;
  private final EventDataConverterManager converterManager;
  private final OperationServiceRegistry operationRegistry;
  private final ConversationUtil conversationUtil;
  private final String waveDomain;
  private final WaveBus waveBus;

  // The conversation wavelet every blip lives in (Wave has no public
  // multi-wavelet UI), serialised the way the operation layer expects.
  //
  // IdConstants.CONVERSATION_ROOT_WAVELET is the bare local id
  // ("conv+root"), but OperationContextImpl deserialises the
  // OperationRequest's wavelet id with ApiIdSerializer
  // (DualIdSerialiser.MODERN), which demands a domain-qualified form
  // ("<domain>/conv+root"). Passing the bare id makes every op that
  // targets an existing wavelet — fetchWave, appendBlip, appendText,
  // annotate, appendMarkup — throw InvalidIdException ("Invalid id
  // 'conv+root'"). createWave is unaffected because it mints the
  // wavelet id itself. Serialise once with the same serialiser the
  // deserialiser uses so the round-trip is exact.
  private final String convRootWaveletId;

  private final ConcurrentMap<Long, SseConnection> subscriptions = new ConcurrentHashMap<Long, SseConnection>();
  private final AtomicLong subscriptionSeq = new AtomicLong();

  @Inject
  public DarudeWaveServlet(
      WaveletProvider waveletProvider,
      EventDataConverterManager converterManager,
      @Named("ActiveApiRegistry") OperationServiceRegistry operationRegistry,
      ConversationUtil conversationUtil,
      @Named(CoreSettingsNames.WAVE_SERVER_DOMAIN) String waveDomain,
      WaveBus waveBus) {
    this.waveletProvider = waveletProvider;
    this.converterManager = converterManager;
    this.operationRegistry = operationRegistry;
    this.conversationUtil = conversationUtil;
    this.waveDomain = waveDomain;
    this.waveBus = waveBus;
    this.convRootWaveletId = ApiIdSerializer.instance().serialiseWaveletId(
        WaveletId.of(waveDomain, IdConstants.CONVERSATION_ROOT_WAVELET));
    // Subscribe once, eagerly, at first injection. The Subscriber
    // interface is idempotent (WaveBus.subscribe ignores duplicates),
    // and the servlet is @Singleton so this runs exactly once per JVM.
    waveBus.subscribe(this);
  }

  @Override
  protected void doPost(HttpServletRequest req, HttpServletResponse resp) throws IOException {
    if (!ensureLoopback(req, resp)) return;

    ParticipantId author = readAuthor(req);
    if (author == null) {
      resp.sendError(HttpServletResponse.SC_UNAUTHORIZED,
          "darude-wave: no session principal; X-Darude-Username header missing or filter not wired");
      return;
    }

    String path = req.getPathInfo();
    if (path == null) path = "";

    try {
      if (path.equals("/createWave")) {
        handleCreateWave(req, resp, author);
      } else if (path.equals("/appendBlip")) {
        handleAppendBlip(req, resp, author);
      } else if (path.equals("/appendText")) {
        handleAppendText(req, resp, author);
      } else if (path.equals("/fetchWave")) {
        handleFetchWave(req, resp, author);
      } else if (path.equals("/annotate")) {
        handleAnnotate(req, resp, author, /* clear */ false);
      } else if (path.equals("/clearAnnotation")) {
        handleAnnotate(req, resp, author, /* clear */ true);
      } else if (path.equals("/appendMarkup")) {
        handleAppendMarkup(req, resp, author);
      } else if (path.equals("/events")) {
        // SSE stream — POST so the filter list rides in the body. The
        // handler blocks for the lifetime of the subscription;
        // returns when the bridge disconnects.
        handleEventsStream(req, resp, author);
      } else {
        resp.sendError(HttpServletResponse.SC_NOT_FOUND,
            "darude-wave: unknown endpoint " + path);
      }
    } catch (Exception e) {
      LOG.warning("darude-wave " + path + " failed: " + e.getMessage(), e);
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: " + e.getClass().getSimpleName() + ": " + e.getMessage());
    }
  }

  /**
   * SSE event stream. One thread per subscription — Jetty allocates
   * a request thread; we hold it for the connection's lifetime
   * draining the per-connection queue. Async-servlet style would
   * scale better but isn't worth the complexity for the expected
   * subscriber count (one bridge per wave grain × a handful of
   * downstream cap subscriptions).
   *
   * Wire format: each event is `data: <json>\n\n` per the SSE spec.
   * Heartbeats are `:keepalive\n\n` comments. The Rust bridge reads
   * the stream line-by-line.
   */
  private void handleEventsStream(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author) throws IOException {
    JsonObject body = readJsonBody(req);
    Set<String> waveIdFilter = new HashSet<String>();
    if (body.has("waveIds") && body.get("waveIds").isJsonArray()) {
      for (JsonElement el : body.getAsJsonArray("waveIds")) {
        if (el != null && el.isJsonPrimitive()) waveIdFilter.add(el.getAsString());
      }
    }

    long id = subscriptionSeq.incrementAndGet();
    SseConnection conn = new SseConnection(id, author, waveIdFilter);
    subscriptions.put(id, conn);

    // SSE headers. Disable response buffering so each event flushes
    // immediately; without this Jetty waits for the buffer to fill
    // and the bridge sees long delays under low traffic.
    resp.setStatus(HttpServletResponse.SC_OK);
    resp.setContentType(CONTENT_TYPE_SSE);
    resp.setCharacterEncoding("UTF-8");
    resp.setHeader("Cache-Control", "no-cache");
    resp.setHeader("X-Accel-Buffering", "no");
    PrintWriter w = resp.getWriter();
    // A leading comment line establishes the stream + flushes
    // through any intermediary buffering before the first real event.
    w.write(": darude-wave subscription " + id + "\n\n");
    w.flush();

    try {
      long nextHeartbeat = System.currentTimeMillis() + SSE_HEARTBEAT_MS;
      while (!Thread.currentThread().isInterrupted() && conn.alive) {
        String evt = conn.queue.poll(1000, TimeUnit.MILLISECONDS);
        if (evt != null) {
          w.write("data: ");
          w.write(evt);
          w.write("\n\n");
          w.flush();
          if (w.checkError()) break;
        } else if (System.currentTimeMillis() >= nextHeartbeat) {
          w.write(":keepalive\n\n");
          w.flush();
          if (w.checkError()) break;
          nextHeartbeat = System.currentTimeMillis() + SSE_HEARTBEAT_MS;
        }
      }
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
    } finally {
      subscriptions.remove(id);
      LOG.info("darude-wave: SSE subscription " + id + " closed (author=" + author + ")");
    }
  }

  // --- WaveBus.Subscriber ---------------------------------------------

  /**
   * Wave's delta committer calls this on every committed delta, on
   * its own thread. We MUST NOT block — fan into per-connection
   * queues and return. If a queue is full, mark the connection
   * dead; the per-connection loop will see `alive == false` and
   * exit, freeing its thread.
   */
  @Override
  public void waveletUpdate(ReadableWaveletData wavelet, DeltaSequence deltas) {
    if (subscriptions.isEmpty() || deltas == null || deltas.isEmpty()) return;
    String waveId = ModernIdSerialiser.INSTANCE.serialiseWaveId(wavelet.getWaveId());
    String waveletId = ModernIdSerialiser.INSTANCE.serialiseWaveletId(wavelet.getWaveletId());
    for (TransformedWaveletDelta delta : deltas) {
      String json = encodeEvent(waveId, waveletId, delta);
      if (json == null) continue;
      for (SseConnection c : subscriptions.values()) {
        if (!c.matches(waveId)) continue;
        if (!c.queue.offer(json)) {
          // Slow consumer — close. The bridge will re-subscribe.
          c.alive = false;
        }
      }
    }
  }

  @Override
  public void waveletCommitted(WaveletName waveletName, HashedVersion version) {
    // Durability commit; not surfaced to subscribers in this MVP
    // (the events we expose are about logical changes, not storage
    // commit). Adding a separate event kind later is trivial.
  }

  /**
   * Turn a delta into the JSON payload the Rust bridge expects.
   * Returns null to skip purely meta-information deltas (e.g. pure
   * NoOp) we don't want to surface.
   */
  private static String encodeEvent(String waveId, String waveletId, TransformedWaveletDelta delta) {
    String author = delta.getAuthor() == null ? "" : delta.getAuthor().getAddress();
    long timestamp = delta.getApplicationTimestamp();
    long version = delta.getResultingVersion() == null ? 0 : delta.getResultingVersion().getVersion();

    // Classify cheaply. We look at the first non-NoOp op and
    // decide; if the delta mixes kinds we fall back to `other` and
    // leave blipId empty.
    String kind = "other";
    String blipId = "";
    boolean ambiguous = false;
    for (WaveletOperation op : delta) {
      String thisKind;
      String thisBlipId = "";
      if (op instanceof AddParticipant) {
        thisKind = "participantAdded";
      } else if (op instanceof RemoveParticipant) {
        thisKind = "participantRemoved";
      } else if (op instanceof WaveletBlipOperation) {
        thisKind = "blipModified";
        thisBlipId = ((WaveletBlipOperation) op).getBlipId();
      } else {
        continue;
      }
      if (kind.equals("other")) {
        kind = thisKind;
        blipId = thisBlipId;
      } else if (!kind.equals(thisKind) || !blipId.equals(thisBlipId)) {
        ambiguous = true;
        break;
      }
    }
    if (ambiguous) {
      kind = "other";
      blipId = "";
    }

    JsonObject out = new JsonObject();
    out.addProperty("waveId", waveId);
    out.addProperty("waveletId", waveletId);
    out.addProperty("author", author);
    out.addProperty("timestamp", timestamp);
    out.addProperty("version", version);
    out.addProperty("kind", kind);
    out.addProperty("blipId", blipId);
    return out.toString();
  }

  /** Per-connection state for an open SSE stream. */
  private static final class SseConnection {
    final long id;
    final ParticipantId author;
    final Set<String> waveIdFilter;  // empty == match all
    final BlockingQueue<String> queue = new ArrayBlockingQueue<String>(SSE_QUEUE_CAPACITY);
    volatile boolean alive = true;

    SseConnection(long id, ParticipantId author, Set<String> waveIdFilter) {
      this.id = id;
      this.author = author;
      this.waveIdFilter = waveIdFilter;
    }

    boolean matches(String waveId) {
      return waveIdFilter.isEmpty() || waveIdFilter.contains(waveId);
    }
  }

  /**
   * createWave — assembles two operations into a single context:
   *   1. ROBOT_CREATE_WAVELET via {@link OperationQueue#createWavelet}
   *      with the caller + any extra participants.
   *   2. (optional) text insertion into the freshly-minted root blip
   *      via the {@link Blip} client model, which enqueues document
   *      ops against the temp blip id. When the server-side context
   *      runs op #1, it binds the temp wave/wavelet/blip ids to real
   *      ones; subsequent ops on the same temp ids see the real
   *      objects. Same pattern WelcomeRobot.greet() uses.
   *
   * Returns the real wave + root blip ids extracted from op #1's
   * JsonRpcResponse data.
   */
  private void handleCreateWave(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author) throws IOException {
    JsonObject body = readJsonBody(req);
    String initialText = stringField(body, "initialBlipText", "");
    Set<String> participants = new HashSet<String>();
    JsonArray ps = body.has("participants") && body.get("participants").isJsonArray()
        ? body.getAsJsonArray("participants") : new JsonArray();
    for (JsonElement el : ps) {
      if (el != null && el.isJsonPrimitive()) participants.add(el.getAsString());
    }

    OperationQueue opQueue = new OperationQueue();
    Wavelet wavelet = opQueue.createWavelet(waveDomain, participants, "");
    if (!initialText.isEmpty()) {
      Blip rootBlip = wavelet.getRootBlip();
      // appendLine pattern from RobotAgentUtil: insert at end-of-content.
      // For a brand-new blip the local model's content is "\n" (an empty
      // line), so .at(length).insert(text) puts the text on that line.
      rootBlip.at(rootBlip.getContent().length()).insert(initialText);
    }

    OperationContextImpl ctx = new OperationContextImpl(
        waveletProvider, converterManager.getEventDataConverter(ProtocolVersion.DEFAULT),
        conversationUtil);

    List<OperationRequest> ops = opQueue.getPendingOperations();
    String createOpId = null;
    for (OperationRequest op : ops) {
      OperationUtil.executeOperation(op, operationRegistry, ctx, author);
      if (createOpId == null
          && OperationType.ROBOT_CREATE_WAVELET.method().equals(op.getMethod())) {
        createOpId = op.getId();
      }
    }
    OperationUtil.submitDeltas(ctx, waveletProvider, LOGGING_LISTENER);

    JsonRpcResponse createResp = createOpId == null ? null : ctx.getResponses().get(createOpId);
    if (createResp == null || createResp.isError()) {
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: create failed: "
              + (createResp == null ? "no response" : createResp.getErrorMessage()));
      return;
    }
    Object waveId = createResp.getData().get(ParamsProperty.WAVE_ID);
    Object blipId = createResp.getData().get(ParamsProperty.BLIP_ID);

    JsonObject out = new JsonObject();
    out.addProperty("waveId", waveId == null ? "" : waveId.toString());
    out.addProperty("rootBlipId", blipId == null ? "" : blipId.toString());
    writeJson(resp, out);
  }

  /**
   * appendBlip — builds one OperationRequest by hand and runs it.
   *
   * Two shapes:
   *   parentBlipId empty → WAVELET_APPEND_BLIP (appends a top-level
   *     reply to the root thread).
   *   parentBlipId set   → BLIP_CONTINUE_THREAD (appends within the
   *     parent's thread).
   *
   * In both cases the BlipData's content holds the plain text;
   * {@code BlipOperationServices.putContentForNewBlip} wraps it in
   * a line container and inserts it into the new blip's document.
   */
  private void handleAppendBlip(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author) throws IOException {
    JsonObject body = readJsonBody(req);
    String waveId = stringField(body, "waveId", "");
    String parentBlipId = stringField(body, "parentBlipId", "");
    String text = stringField(body, "text", "");
    if (waveId.isEmpty()) {
      resp.sendError(HttpServletResponse.SC_BAD_REQUEST, "darude-wave: waveId required");
      return;
    }
    // Convention: the conversation wavelet is always conv+root.
    // Wave doesn't have a public multi-wavelet UI, so all blips a
    // user interacts with live here. (Other wavelets like user+<id>
    // are private metadata and not relevant to the bridge.)
    String waveletId = convRootWaveletId;

    // Temp blip id the handler binds to the real new blip via
    // context.putBlip(); the same format OperationQueue uses, so the
    // event converter recognises it.
    String tempBlipId = "TBD_" + waveletId + "_" + System.nanoTime();

    BlipData blipData = new BlipData();
    blipData.setWaveId(waveId);
    blipData.setWaveletId(waveletId);
    blipData.setBlipId(tempBlipId);
    blipData.setContent(text);

    String method;
    OperationRequest op;
    if (parentBlipId == null || parentBlipId.isEmpty()) {
      method = OperationType.WAVELET_APPEND_BLIP.method();
      // Cast (String) to disambiguate from the 4-arg constructor.
      op = new OperationRequest(method, "appendOp", waveId, waveletId, (String) null,
          Parameter.of(ParamsProperty.BLIP_DATA, blipData));
    } else {
      method = OperationType.BLIP_CONTINUE_THREAD.method();
      op = new OperationRequest(method, "appendOp", waveId, waveletId, parentBlipId,
          Parameter.of(ParamsProperty.BLIP_DATA, blipData));
    }

    OperationContextImpl ctx = new OperationContextImpl(
        waveletProvider, converterManager.getEventDataConverter(ProtocolVersion.DEFAULT),
        conversationUtil);
    OperationUtil.executeOperation(op, operationRegistry, ctx, author);
    OperationUtil.submitDeltas(ctx, waveletProvider, LOGGING_LISTENER);

    JsonRpcResponse opResp = ctx.getResponses().get("appendOp");
    if (opResp == null || opResp.isError()) {
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: append failed: "
              + (opResp == null ? "no response" : opResp.getErrorMessage()));
      return;
    }
    // BlipCreatedEvent → response data carries the new blip id under
    // NEW_BLIP_ID. Fall back to BLIP_ID in case the converter version
    // surfaces it under the legacy key.
    Object newId = opResp.getData().get(ParamsProperty.NEW_BLIP_ID);
    if (newId == null) newId = opResp.getData().get(ParamsProperty.BLIP_ID);
    JsonObject out = new JsonObject();
    out.addProperty("blipId", newId == null ? "" : newId.toString());
    writeJson(resp, out);
  }

  /**
   * appendText — one chunk into an existing blip. Implemented as a
   * {@code document.modify} operation with {@code INSERT_AFTER} and
   * no range/index/query, which {@link DocumentModifyService}
   * defaults to "entire document" — so {@code INSERT_AFTER} on that
   * range targets the end of the blip. Each call commits one delta.
   *
   * No response payload beyond a 200; the bridge's writer cap is
   * the unit of identity here, the resulting blip already has its
   * id from the create/append path.
   */
  private void handleAppendText(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author) throws IOException {
    JsonObject body = readJsonBody(req);
    String waveId = stringField(body, "waveId", "");
    String blipId = stringField(body, "blipId", "");
    String text = stringField(body, "text", "");
    if (waveId.isEmpty() || blipId.isEmpty()) {
      resp.sendError(HttpServletResponse.SC_BAD_REQUEST,
          "darude-wave: waveId + blipId required");
      return;
    }
    if (text.isEmpty()) {
      // No-op call; don't burn a delta for an empty insert.
      writeJson(resp, new JsonObject());
      return;
    }
    String waveletId = convRootWaveletId;

    DocumentModifyAction action = new DocumentModifyAction(
        ModifyHow.INSERT_AFTER,
        Collections.singletonList(text),
        /* annotationKey */ null,
        /* elements */ null,
        /* bundledAnnotations */ null,
        /* useMarkup */ false);

    OperationRequest op = new OperationRequest(
        OperationType.DOCUMENT_MODIFY.method(),
        "appendTextOp",
        waveId, waveletId, blipId,
        Parameter.of(ParamsProperty.MODIFY_ACTION, action));

    OperationContextImpl ctx = new OperationContextImpl(
        waveletProvider, converterManager.getEventDataConverter(ProtocolVersion.DEFAULT),
        conversationUtil);
    OperationUtil.executeOperation(op, operationRegistry, ctx, author);
    OperationUtil.submitDeltas(ctx, waveletProvider, LOGGING_LISTENER);

    JsonRpcResponse opResp = ctx.getResponses().get("appendTextOp");
    if (opResp != null && opResp.isError()) {
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: appendText failed: " + opResp.getErrorMessage());
      return;
    }
    writeJson(resp, new JsonObject());
  }

  /**
   * fetchWave — read the conversation wavelet through the same
   * machinery the robot Data API uses ({@code robot.fetchWave} →
   * {@link org.waveprotocol.box.server.robots.operations.FetchWaveService}).
   * The event-data converter walks the conversation and produces a
   * {@link BlipData} per blip whose content is the API text view of
   * the document and whose annotation list carries the rich-text
   * ranges (style/*, link/*, ...) in those same text coordinates.
   *
   *   in:  {"waveId":"local.net!w+..."}
   *   out: {"title":"...","rootBlipId":"b+...","participants":[...],
   *         "lastModified":123,
   *         "blips":[{"blipId":"b+...","parentBlipId":"","creator":"...",
   *                   "contributors":[...],"lastModified":123,
   *                   "text":"\nhello",
   *                   "annotations":[{"key":"style/fontWeight",
   *                                   "value":"bold","start":1,"end":3}]}]}
   *
   * One endpoint serves both wave.v1.getWave (wave-level view) and
   * wave.v1.getBlip (single blip + annotations) — the bridge filters.
   */
  private void handleFetchWave(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author) throws IOException {
    JsonObject body = readJsonBody(req);
    String waveId = stringField(body, "waveId", "");
    if (waveId.isEmpty()) {
      resp.sendError(HttpServletResponse.SC_BAD_REQUEST, "darude-wave: waveId required");
      return;
    }
    String waveletId = convRootWaveletId;

    OperationRequest op = new OperationRequest(
        OperationType.ROBOT_FETCH_WAVE.method(), "fetchOp", waveId, waveletId);

    OperationContextImpl ctx = new OperationContextImpl(
        waveletProvider, converterManager.getEventDataConverter(ProtocolVersion.DEFAULT),
        conversationUtil);
    OperationUtil.executeOperation(op, operationRegistry, ctx, author);
    // Read-only — nothing to submit.

    JsonRpcResponse opResp = ctx.getResponses().get("fetchOp");
    if (opResp == null || opResp.isError()) {
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: fetchWave failed: "
              + (opResp == null ? "no response" : opResp.getErrorMessage()));
      return;
    }
    Object waveletObj = opResp.getData().get(ParamsProperty.WAVELET_DATA);
    Object blipsObj = opResp.getData().get(ParamsProperty.BLIPS);

    JsonObject out = new JsonObject();
    if (waveletObj instanceof WaveletData) {
      WaveletData wd = (WaveletData) waveletObj;
      out.addProperty("title", wd.getTitle() == null ? "" : wd.getTitle());
      out.addProperty("rootBlipId", wd.getRootBlipId() == null ? "" : wd.getRootBlipId());
      out.addProperty("lastModified", wd.getLastModifiedTime());
      JsonArray ps = new JsonArray();
      if (wd.getParticipants() != null) {
        // Gson bundled in the Wave jar predates JsonArray.add(String).
        for (String p : wd.getParticipants()) ps.add(new JsonPrimitive(p));
      }
      out.add("participants", ps);
    }
    JsonArray blips = new JsonArray();
    if (blipsObj instanceof Map) {
      for (Object v : ((Map<?, ?>) blipsObj).values()) {
        if (!(v instanceof BlipData)) continue;
        BlipData bd = (BlipData) v;
        JsonObject b = new JsonObject();
        b.addProperty("blipId", bd.getBlipId() == null ? "" : bd.getBlipId());
        b.addProperty("parentBlipId", bd.getParentBlipId() == null ? "" : bd.getParentBlipId());
        b.addProperty("creator", bd.getCreator() == null ? "" : bd.getCreator());
        b.addProperty("lastModified", bd.getLastModifiedTime());
        b.addProperty("text", bd.getContent() == null ? "" : bd.getContent());
        JsonArray contributors = new JsonArray();
        if (bd.getContributors() != null) {
          for (String c : bd.getContributors()) contributors.add(new JsonPrimitive(c));
        }
        b.add("contributors", contributors);
        JsonArray annotations = new JsonArray();
        if (bd.getAnnotations() != null) {
          for (Annotation a : bd.getAnnotations()) {
            if (a == null || a.getRange() == null) continue;
            JsonObject aj = new JsonObject();
            aj.addProperty("key", a.getName() == null ? "" : a.getName());
            aj.addProperty("value", a.getValue() == null ? "" : a.getValue());
            aj.addProperty("start", a.getRange().getStart());
            aj.addProperty("end", a.getRange().getEnd());
            annotations.add(aj);
          }
        }
        b.add("annotations", annotations);
        blips.add(b);
      }
    }
    out.add("blips", blips);
    writeJson(resp, out);
  }

  /**
   * annotate / clearAnnotation — set or remove one annotation over a
   * [start, end) range of a blip's API text. document.modify with
   * ModifyHow.ANNOTATE (or CLEAR_ANNOTATION) plus an explicit RANGE
   * parameter; {@code DocumentModifyService} transforms the API text
   * offsets to XML offsets and calls {@code doc.setAnnotation}.
   * Styling keys the Wave client renders live under style/*
   * (style/fontWeight, style/fontStyle, style/textDecoration,
   * style/color, ...); link/manual makes the range a hyperlink.
   */
  private void handleAnnotate(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author, boolean clear)
      throws IOException {
    JsonObject body = readJsonBody(req);
    String waveId = stringField(body, "waveId", "");
    String blipId = stringField(body, "blipId", "");
    String key = stringField(body, "key", "");
    String value = stringField(body, "value", "");
    int start = intField(body, "start", -1);
    int end = intField(body, "end", -1);
    if (waveId.isEmpty() || blipId.isEmpty() || key.isEmpty()) {
      resp.sendError(HttpServletResponse.SC_BAD_REQUEST,
          "darude-wave: waveId + blipId + key required");
      return;
    }
    if (start < 0 || end <= start) {
      resp.sendError(HttpServletResponse.SC_BAD_REQUEST,
          "darude-wave: need 0 <= start < end");
      return;
    }
    String waveletId = convRootWaveletId;

    DocumentModifyAction action = new DocumentModifyAction(
        clear ? ModifyHow.CLEAR_ANNOTATION : ModifyHow.ANNOTATE,
        Collections.singletonList(value),
        key,
        /* elements */ null,
        /* bundledAnnotations */ null,
        /* useMarkup */ false);

    OperationRequest op = new OperationRequest(
        OperationType.DOCUMENT_MODIFY.method(),
        "annotateOp",
        waveId, waveletId, blipId,
        Parameter.of(ParamsProperty.MODIFY_ACTION, action),
        Parameter.of(ParamsProperty.RANGE, new Range(start, end)));

    OperationContextImpl ctx = new OperationContextImpl(
        waveletProvider, converterManager.getEventDataConverter(ProtocolVersion.DEFAULT),
        conversationUtil);
    OperationUtil.executeOperation(op, operationRegistry, ctx, author);
    OperationUtil.submitDeltas(ctx, waveletProvider, LOGGING_LISTENER);

    JsonRpcResponse opResp = ctx.getResponses().get("annotateOp");
    if (opResp != null && opResp.isError()) {
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: annotate failed: " + opResp.getErrorMessage());
      return;
    }
    writeJson(resp, new JsonObject());
  }

  /**
   * appendMarkup — document.appendMarkup, handled by
   * {@code BlipOperationServices}: the markup string is parsed as an
   * XML fragment ({@code XmlStringBuilder.createFromXmlString}) and
   * appended as a new line. Only vocabulary valid in Wave's
   * conversation document schema is accepted; arbitrary HTML styling
   * tags are not — styling goes through /annotate. A parse or schema
   * failure errors the operation without touching the blip.
   */
  private void handleAppendMarkup(
      HttpServletRequest req, HttpServletResponse resp, ParticipantId author) throws IOException {
    JsonObject body = readJsonBody(req);
    String waveId = stringField(body, "waveId", "");
    String blipId = stringField(body, "blipId", "");
    String markup = stringField(body, "markup", "");
    if (waveId.isEmpty() || blipId.isEmpty()) {
      resp.sendError(HttpServletResponse.SC_BAD_REQUEST,
          "darude-wave: waveId + blipId required");
      return;
    }
    if (markup.isEmpty()) {
      writeJson(resp, new JsonObject());
      return;
    }
    String waveletId = convRootWaveletId;

    OperationRequest op = new OperationRequest(
        OperationType.DOCUMENT_APPEND_MARKUP.method(),
        "markupOp",
        waveId, waveletId, blipId,
        Parameter.of(ParamsProperty.CONTENT, markup));

    OperationContextImpl ctx = new OperationContextImpl(
        waveletProvider, converterManager.getEventDataConverter(ProtocolVersion.DEFAULT),
        conversationUtil);
    OperationUtil.executeOperation(op, operationRegistry, ctx, author);
    OperationUtil.submitDeltas(ctx, waveletProvider, LOGGING_LISTENER);

    JsonRpcResponse opResp = ctx.getResponses().get("markupOp");
    if (opResp != null && opResp.isError()) {
      resp.sendError(HttpServletResponse.SC_INTERNAL_SERVER_ERROR,
          "darude-wave: appendMarkup failed: " + opResp.getErrorMessage());
      return;
    }
    writeJson(resp, new JsonObject());
  }

  // --- helpers ---------------------------------------------------------

  /** True if the request can proceed; false (and a 403) if it can't. */
  private static boolean ensureLoopback(HttpServletRequest req, HttpServletResponse resp)
      throws IOException {
    String addr = req.getRemoteAddr();
    if (addr == null
        || !(addr.equals("127.0.0.1") || addr.equals("::1") || addr.equals("0:0:0:0:0:0:0:1"))) {
      resp.sendError(HttpServletResponse.SC_FORBIDDEN,
          "darude-wave: loopback only (saw " + addr + ")");
      return false;
    }
    return true;
  }

  /**
   * Read the session principal stamped by DarudeAuthFilter. The
   * X-Darude-Username header is the source of truth; if the filter
   * has run, session.user is set. We also accept a present-but-
   * sessionless request (filter failure) by re-deriving from the
   * header — keeps the bridge from getting wedged by a transient.
   */
  private ParticipantId readAuthor(HttpServletRequest req) {
    HttpSession session = req.getSession(false);
    if (session != null) {
      Object u = session.getAttribute(USER_FIELD);
      if (u instanceof ParticipantId) return (ParticipantId) u;
    }
    String handle = req.getHeader("X-Darude-Username");
    if (handle == null || handle.isEmpty()) return null;
    try {
      return ParticipantId.of(handle.trim().toLowerCase() + "@" + waveDomain);
    } catch (Exception e) {
      return null;
    }
  }

  private static JsonObject readJsonBody(HttpServletRequest req) throws IOException {
    StringBuilder buf = new StringBuilder();
    try (BufferedReader r = req.getReader()) {
      char[] chunk = new char[1024];
      int n;
      while ((n = r.read(chunk)) > 0) buf.append(chunk, 0, n);
    }
    if (buf.length() == 0) return new JsonObject();
    JsonElement el = new JsonParser().parse(buf.toString());
    return el.isJsonObject() ? el.getAsJsonObject() : new JsonObject();
  }

  private static String stringField(JsonObject obj, String key, String dflt) {
    if (!obj.has(key)) return dflt;
    JsonElement el = obj.get(key);
    if (el == null || el.isJsonNull() || !el.isJsonPrimitive()) return dflt;
    return el.getAsString();
  }

  private static int intField(JsonObject obj, String key, int dflt) {
    if (!obj.has(key)) return dflt;
    JsonElement el = obj.get(key);
    if (el == null || el.isJsonNull() || !el.isJsonPrimitive()) return dflt;
    try {
      return el.getAsInt();
    } catch (NumberFormatException e) {
      return dflt;
    }
  }

  private static void writeJson(HttpServletResponse resp, JsonObject body) throws IOException {
    resp.setStatus(HttpServletResponse.SC_OK);
    resp.setContentType(CONTENT_TYPE_JSON);
    try (PrintWriter w = resp.getWriter()) {
      w.write(body.toString());
    }
  }
}
