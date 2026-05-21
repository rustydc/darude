// Copyright 2026 Darude contributors. Licensed under Apache 2.0.
package com.darude.wave;

import com.google.gson.JsonArray;
import com.google.gson.JsonElement;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import com.google.inject.Inject;
import com.google.inject.Singleton;
import com.google.inject.name.Named;
import com.google.wave.api.Blip;
import com.google.wave.api.BlipData;
import com.google.wave.api.JsonRpcConstant.ParamsProperty;
import com.google.wave.api.JsonRpcResponse;
import com.google.wave.api.OperationQueue;
import com.google.wave.api.OperationRequest;
import com.google.wave.api.OperationType;
import com.google.wave.api.OperationRequest.Parameter;
import com.google.wave.api.ProtocolVersion;
import com.google.wave.api.Wavelet;
import com.google.wave.api.data.converter.EventDataConverterManager;

import org.waveprotocol.box.server.CoreSettingsNames;
import org.waveprotocol.box.server.robots.OperationContextImpl;
import org.waveprotocol.box.server.robots.OperationServiceRegistry;
import org.waveprotocol.box.server.robots.util.ConversationUtil;
import org.waveprotocol.box.server.robots.util.LoggingRequestListener;
import org.waveprotocol.box.server.robots.util.OperationUtil;
import org.waveprotocol.box.server.waveserver.WaveletProvider;
import org.waveprotocol.wave.model.id.IdConstants;
import org.waveprotocol.wave.model.wave.ParticipantId;
import org.waveprotocol.wave.util.logging.Log;

import javax.servlet.http.HttpServlet;
import javax.servlet.http.HttpServletRequest;
import javax.servlet.http.HttpServletResponse;
import javax.servlet.http.HttpSession;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.PrintWriter;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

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
 * Defense-in-depth: even with the proxy block, every request goes
 * through {@link #ensureLoopback} which 403s anything that didn't
 * arrive on 127.0.0.1 / ::1. Wave only listens on the loopback
 * connector so this should always succeed for legitimate callers.
 */
@Singleton
@SuppressWarnings("serial")
public final class DarudeWaveServlet extends HttpServlet {

  private static final Log LOG = Log.get(DarudeWaveServlet.class);
  private static final String CONTENT_TYPE_JSON = "application/json";
  private static final WaveletProvider.SubmitRequestListener LOGGING_LISTENER =
      new LoggingRequestListener(LOG);
  private static final String USER_FIELD = "user";

  private final WaveletProvider waveletProvider;
  private final EventDataConverterManager converterManager;
  private final OperationServiceRegistry operationRegistry;
  private final ConversationUtil conversationUtil;
  private final String waveDomain;

  @Inject
  public DarudeWaveServlet(
      WaveletProvider waveletProvider,
      EventDataConverterManager converterManager,
      @Named("ActiveApiRegistry") OperationServiceRegistry operationRegistry,
      ConversationUtil conversationUtil,
      @Named(CoreSettingsNames.WAVE_SERVER_DOMAIN) String waveDomain) {
    this.waveletProvider = waveletProvider;
    this.converterManager = converterManager;
    this.operationRegistry = operationRegistry;
    this.conversationUtil = conversationUtil;
    this.waveDomain = waveDomain;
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
    String waveletId = IdConstants.CONVERSATION_ROOT_WAVELET;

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

  private static void writeJson(HttpServletResponse resp, JsonObject body) throws IOException {
    resp.setStatus(HttpServletResponse.SC_OK);
    resp.setContentType(CONTENT_TYPE_JSON);
    try (PrintWriter w = resp.getWriter()) {
      w.write(body.toString());
    }
  }
}
